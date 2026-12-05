import { afterEach, expect, jest, spyOn, test } from "bun:test";
import { mkdirSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import * as embedding from "../../features/magic-context/memory/embedding";
import { hostTurn } from "../../features/magic-context/memory/embedding-worker-observer.fixture";
import { insertMemory } from "../../features/magic-context/memory/storage-memory";
import { loadAllEmbeddings } from "../../features/magic-context/memory/storage-memory-embeddings";
import { runMigrations } from "../../features/magic-context/migrations";
import { initializeDatabase } from "../../features/magic-context/storage-db";
import { getAutoSearchHintDecisions } from "../../features/magic-context/storage-meta-persisted";
import {
    clearSession,
    getOrCreateSessionMeta,
} from "../../features/magic-context/storage-meta-session";
import { sessionMetaCollectionSelect } from "../../features/magic-context/storage-session-collections";
import { Database } from "../../shared/sqlite";
import { startGatedSqliteWriteLocker } from "../../shared/sqlite-write-locker-test-support";
import { createTestTempDirFromPath } from "../../shared/test-temp-dir";
import * as workerShutdown from "../../shared/worker-shutdown";
import { clearAutoSearchForSession, runAutoSearchHint } from "./auto-search-runner";
import { autoSearchTestSnapshot } from "./auto-search-snapshot.fixture";
import { persistAutoSearchDecision, queueAutoSearchBackfill } from "./auto-search-worker-client";

const root = join(tmpdir(), "magic-context", "auto-search-followup");
mkdirSync(root, { recursive: true });
const dbs: Database[] = [];
function fixture() {
    const path = join(createTestTempDirFromPath(join(root, "contract-")), "context.db");
    const db = new Database(path);
    dbs.push(db);
    initializeDatabase(db);
    runMigrations(db);
    return { db, path };
}
afterEach(() => {
    for (const db of dbs.splice(0)) db.close();
});

function observeBackfillClose() {
    const create = workerShutdown.createWorkerShutdown;
    const messages: unknown[] = [];
    const restore: Array<() => void> = [];
    let closed: Promise<void> | undefined;
    const observe = spyOn(workerShutdown, "createWorkerShutdown").mockImplementation(
        (worker, site, deadline) => {
            const shutdown = create(worker, site, deadline);
            if (site !== "auto-search") return shutdown;
            const send = worker.postMessage.bind(worker);
            const spy = spyOn(worker, "postMessage").mockImplementation((message, transfer) => {
                messages.push(message);
                send(message, transfer);
            });
            restore.push(() => spy.mockRestore());
            return { close: () => (closed = shutdown.close()) };
        },
    );
    return {
        messages,
        async join() {
            if (!closed)
                throw new Error("Session cleanup did not request auto-search worker close");
            await closed;
        },
        restore() {
            observe.mockRestore();
            for (const undo of restore) undo();
        },
    };
}

for (const mismatch of ["provider", "dimensions"] as const) {
    test(`passage RPC rejects mismatched ${mismatch} before storing a vector`, async () => {
        const { db } = fixture();
        const project = `git:contract-${mismatch}`;
        const initial = autoSearchTestSnapshot(project);
        const memory = insertMemory(db, {
            projectPath: project,
            category: "ARCHITECTURE_DECISIONS",
            content: "historian cache wiring",
        });
        const snapshot = spyOn(embedding, "getProjectEmbeddingSnapshot").mockReturnValue(initial);
        const batch = spyOn(embedding, "embedBatchForProject").mockImplementation(async () => {
            if (mismatch === "provider")
                snapshot.mockReturnValue({ ...initial, providerIdentity: "another-provider" });
            return {
                vectors: [new Float32Array(mismatch === "dimensions" ? [1, 0, 0] : [1, 0])],
                modelId: initial.modelId,
                generation: initial.generation,
            };
        });
        try {
            const query = spyOn(embedding, "embedTextForProject").mockResolvedValue({
                vector: new Float32Array([1, 0]),
                modelId: initial.modelId,
                chunkModelId: initial.chunkModelId,
                generation: 1,
            });
            try {
                await queueAutoSearchBackfill(db, "contract", project, "historian cache wiring");
            } finally {
                query.mockRestore();
            }
            expect(batch).toHaveBeenCalledTimes(1);
            expect(loadAllEmbeddings(db, project, initial.modelId).has(memory.id)).toBe(false);
        } finally {
            batch.mockRestore();
            snapshot.mockRestore();
        }
    });
}

test("owner-persisted hint has identical SOFT replay on two connections", async () => {
    const { db, path } = fixture();
    const reader = new Database(path);
    dbs.push(reader);
    const sessionId = "accepted-two-connections";
    const decision = {
        messageId: "user",
        decision: "hint" as const,
        text: "\n\n<ctx-search-hint>accepted fragment</ctx-search-hint>",
    };
    expect((await persistAutoSearchDecision(db, sessionId, decision, performance.now()))?.ok).toBe(
        true,
    );
    expect(getAutoSearchHintDecisions(reader, sessionId)).toEqual([decision]);
    const raw = db
        .prepare(
            `SELECT ${sessionMetaCollectionSelect("auto_search_hint_decisions", "decisions", db)} FROM session_meta WHERE session_id=?`,
        )
        .get(sessionId) as { decisions: string };
    expect(JSON.parse(raw.decisions)).toEqual([decision]);
    const outputs: string[] = [];
    for (const connection of [db, reader]) {
        const messages = [
            { info: { id: "user", role: "user" }, parts: [{ type: "text", text: "question" }] },
            {
                info: { id: "assistant", role: "assistant" },
                parts: [{ type: "text", text: "answer" }],
            },
        ];
        await runAutoSearchHint({
            db: connection,
            sessionId,
            messages,
            options: {
                enabled: true,
                projectPath: "git:accepted",
                scoreThreshold: 0,
                minPromptChars: 1,
            },
        });
        outputs.push(JSON.stringify(messages));
    }
    expect(outputs[1]).toBe(outputs[0]);
    expect(outputs[0]).toContain("accepted fragment");
});

test("backfill starts after the served decision and cannot change its bytes", async () => {
    const { db } = fixture();
    const project = "git:separate-backfill";
    const initial = autoSearchTestSnapshot(project);
    const memory = insertMemory(db, {
        projectPath: project,
        category: "ARCHITECTURE_DECISIONS",
        content: "historian cache wiring details",
    });
    const snapshot = spyOn(embedding, "getProjectEmbeddingSnapshot").mockReturnValue(initial);
    const query = spyOn(embedding, "embedTextForProject").mockResolvedValue({
        vector: new Float32Array([1, 0]),
        modelId: initial.modelId,
        chunkModelId: initial.chunkModelId,
        generation: 1,
    });
    const batch = spyOn(embedding, "embedBatchForProject").mockImplementation(async () => {
        expect(getAutoSearchHintDecisions(db, "separate")[0]?.decision).toBe("hint");
        return { vectors: [new Float32Array([1, 0])], modelId: initial.modelId, generation: 1 };
    });
    try {
        const messages = [
            {
                info: { id: "user", role: "user" },
                parts: [{ type: "text", text: "historian cache wiring" }],
            },
        ];
        await runAutoSearchHint({
            db,
            sessionId: "separate",
            messages,
            options: { enabled: true, projectPath: project, minPromptChars: 1, scoreThreshold: 0 },
        });
        const served = JSON.stringify(messages);
        expect(batch).toHaveBeenCalledTimes(0);
        await queueAutoSearchBackfill(db, "separate", project, "historian cache wiring");
        expect(batch).toHaveBeenCalled();
        expect(loadAllEmbeddings(db, project, initial.modelId).has(memory.id)).toBe(true);
        expect(JSON.stringify(messages)).toBe(served);
    } finally {
        snapshot.mockRestore();
        query.mockRestore();
        batch.mockRestore();
    }
});

test("cleanup cancels queued backfill before it requests embeddings", async () => {
    const { db } = fixture();
    const batch = spyOn(embedding, "embedBatchForProject");
    try {
        const pending = queueAutoSearchBackfill(db, "queued-cleanup", "git:cleanup", "question");
        clearAutoSearchForSession("queued-cleanup");
        await pending;
        expect(batch).toHaveBeenCalledTimes(0);
        expect(getAutoSearchHintDecisions(db, "queued-cleanup")).toEqual([]);
    } finally {
        batch.mockRestore();
    }
});

test("cleanup discards an active backfill's late passage result after session recreation", async () => {
    const { db } = fixture();
    const project = "git:active-cleanup";
    const initial = autoSearchTestSnapshot(project);
    const memory = insertMemory(db, {
        projectPath: project,
        category: "ARCHITECTURE_DECISIONS",
        content: "historian cache wiring details",
    });
    getOrCreateSessionMeta(db, "active-cleanup");
    const snapshot = spyOn(embedding, "getProjectEmbeddingSnapshot").mockReturnValue(initial);
    const query = spyOn(embedding, "embedTextForProject").mockResolvedValue({
        vector: new Float32Array([1, 0]),
        modelId: initial.modelId,
        chunkModelId: initial.chunkModelId,
        generation: 1,
    });
    let started!: () => void;
    const reached = new Promise<void>((resolve) => {
        started = resolve;
    });
    let release!: (value: { vectors: Float32Array[]; modelId: string; generation: number }) => void;
    let signal: AbortSignal | undefined;
    const batch = spyOn(embedding, "embedBatchForProject").mockImplementation(
        async (_project, _texts, currentSignal) => {
            signal = currentSignal;
            started();
            return new Promise((resolve) => {
                release = resolve;
            });
        },
    );
    jest.useFakeTimers({ doNotFake: ["setImmediate"] });
    const worker = observeBackfillClose();
    try {
        const pending = queueAutoSearchBackfill(db, "active-cleanup", project, "question");
        jest.advanceTimersByTime(0);
        await reached;
        clearSession(db, "active-cleanup");
        getOrCreateSessionMeta(db, "active-cleanup");
        await pending;
        expect(signal?.aborted).toBe(true);
        const messagesBeforeLateReply = [...worker.messages];
        release({ vectors: [new Float32Array([1, 0])], modelId: initial.modelId, generation: 1 });
        // The provider promise's continuation has run by the next event-loop turn.
        // It must not send anything else to the closing worker.
        await hostTurn();
        expect(worker.messages).toEqual(messagesBeforeLateReply);
        await worker.join();
        expect(loadAllEmbeddings(db, project, initial.modelId).has(memory.id)).toBe(false);
        expect(getAutoSearchHintDecisions(db, "active-cleanup")).toEqual([]);
    } finally {
        worker.restore();
        jest.useRealTimers();
        snapshot.mockRestore();
        query.mockRestore();
        batch.mockRestore();
    }
});

test("cleanup closes an active backfill's worker before clearing the session", async () => {
    const { db } = fixture();
    const project = "git:active-close";
    const initial = autoSearchTestSnapshot(project);
    insertMemory(db, {
        projectPath: project,
        category: "ARCHITECTURE_DECISIONS",
        content: "historian cache wiring details",
    });
    getOrCreateSessionMeta(db, "active-close");
    const snapshot = spyOn(embedding, "getProjectEmbeddingSnapshot").mockReturnValue(initial);
    const query = spyOn(embedding, "embedTextForProject").mockResolvedValue({
        vector: new Float32Array([1, 0]),
        modelId: initial.modelId,
        chunkModelId: initial.chunkModelId,
        generation: 1,
    });
    const reached = Promise.withResolvers<void>();
    // The worker now waits for this batch with its writable connection open.
    const batch = spyOn(embedding, "embedBatchForProject").mockImplementation(() => {
        reached.resolve();
        return new Promise(() => {});
    });
    const before = workerShutdown.getWorkerShutdownStats().get("auto-search") ?? {
        graceful: 0,
        forced: 0,
    };
    jest.useFakeTimers();
    const worker = observeBackfillClose();
    try {
        const pending = queueAutoSearchBackfill(db, "active-close", project, "question");
        jest.advanceTimersByTime(0);
        await reached.promise;
        expect(() => clearSession(db, "active-close")).not.toThrow();
        await pending;
        // Join the real worker's exit with the forced-termination timer still frozen.
        await worker.join();
        expect(workerShutdown.getWorkerShutdownStats().get("auto-search")).toEqual({
            graceful: before.graceful + 1,
            forced: before.forced,
        });
    } finally {
        worker.restore();
        jest.useRealTimers();
        snapshot.mockRestore();
        query.mockRestore();
        batch.mockRestore();
    }
});

test("golden hybrid hint matches master's search for the same stored-vector snapshot", async () => {
    const { db } = fixture();
    const { unifiedSearch } = await import("../../features/magic-context/search");
    const { saveEmbedding } = await import(
        "../../features/magic-context/memory/storage-memory-embeddings"
    );
    const { buildAutoSearchHint } = await import("./auto-search-hint");
    const { searchAutoHint } = await import("./auto-search-worker-client");
    const project = "git:hybrid-golden";
    const initial = autoSearchTestSnapshot(project);
    const memory = insertMemory(db, {
        projectPath: project,
        category: "ARCHITECTURE_DECISIONS",
        content: "historian cache wiring details",
    });
    saveEmbedding(db, memory.id, new Float32Array([1, 0]), initial.modelId);
    const snapshot = spyOn(embedding, "getProjectEmbeddingSnapshot").mockReturnValue(initial);
    const batch = spyOn(embedding, "embedBatchForProject");
    const options = {
        autoHint: true,
        sources: ["memory" as const],
        countRetrievals: false,
        measurementDisabled: true,
        embeddingEnabled: true,
        isEmbeddingRuntimeEnabled: () => true,
        embedQuery: async () => ({
            vector: new Float32Array([1, 0]),
            modelId: initial.modelId,
            chunkModelId: initial.chunkModelId,
            generation: 1,
        }),
    };
    try {
        const master = await unifiedSearch(
            db,
            "golden",
            project,
            "historian cache wiring",
            options,
        );
        const worker = await searchAutoHint(
            db,
            "golden",
            project,
            "historian cache wiring",
            options,
        );
        expect(worker).toEqual(master);
        expect(worker[0]?.source === "memory" && worker[0].matchType).toBe("hybrid");
        const golden =
            "<ctx-search-hint>\nYour memory may contain 1 related fragment:\n- historian cache wiring details\nIf the fragments above seem relevant to the current request, you may run ctx_search to retrieve full context. Otherwise ignore.\n</ctx-search-hint>";
        expect(buildAutoSearchHint(master)).toBe(golden);
        expect(buildAutoSearchHint(worker)).toBe(golden);
        expect(batch).toHaveBeenCalledTimes(0);
    } finally {
        snapshot.mockRestore();
        batch.mockRestore();
    }
});

test("busy background backfill leaves vectors and hint decisions untouched", async () => {
    const { db, path } = fixture();
    const project = "git:bounded-backfill";
    const initial = autoSearchTestSnapshot(project);
    const memory = insertMemory(db, {
        projectPath: project,
        category: "ARCHITECTURE_DECISIONS",
        content: "historian cache wiring details",
    });
    const lock = await startGatedSqliteWriteLocker(path);
    const snapshot = spyOn(embedding, "getProjectEmbeddingSnapshot").mockReturnValue(initial);
    const query = spyOn(embedding, "embedTextForProject").mockResolvedValue({
        vector: new Float32Array([1, 0]),
        modelId: initial.modelId,
        chunkModelId: initial.chunkModelId,
        generation: 1,
    });
    const batch = spyOn(embedding, "embedBatchForProject").mockResolvedValue({
        vectors: [new Float32Array([1, 0])],
        modelId: initial.modelId,
        generation: 1,
    });
    jest.useFakeTimers();
    const worker = observeBackfillClose();
    try {
        const job = queueAutoSearchBackfill(
            db,
            "bounded-backfill",
            project,
            "historian cache wiring",
        );
        jest.advanceTimersByTime(0);
        // SQLite refuses the worker while the writer stays held. The caller's
        // backfill deadline cannot stand in for the worker's actual result.
        await job;
        await worker.join();
        expect(batch).toHaveBeenCalledTimes(1);
        expect(loadAllEmbeddings(db, project, initial.modelId).has(memory.id)).toBe(false);
        expect(getAutoSearchHintDecisions(db, "bounded-backfill")).toEqual([]);
        expect(
            db.prepare("SELECT 1 FROM session_meta WHERE session_id='bounded-backfill'").get(),
        ).toBeFalsy();
    } finally {
        worker.restore();
        jest.useRealTimers();
        lock.release();
        expect(await lock.exited).toBe(0);
        snapshot.mockRestore();
        query.mockRestore();
        batch.mockRestore();
    }
});
