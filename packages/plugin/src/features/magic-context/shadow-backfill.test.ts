import { afterEach, describe, expect, it, spyOn } from "bun:test";
import { rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import type { EmbeddingConfig } from "../../config/schema/magic-context";
import { formatEmbedStatusText } from "../../hooks/magic-context/format-embed-status";
import * as logger from "../../shared/logger";
import { createTestTempDirFromPath } from "../../shared/test-temp-dir";
import { createCtxMemoryTools } from "../../tools/ctx-memory/tools";
import {
    buildCanonicalChunkTextFromFts,
    chunkCanonicalText,
    chunkEmbeddingWindowsAreCurrent,
    replaceCompartmentChunkEmbeddings,
} from "./compartment-chunk-embedding";
import { embedAndStoreCompartmentChunks } from "./compartment-embedding";
import { appendCompartments, getCompartments } from "./compartment-storage";
import type { GitCommit } from "./git-commits/git-log-reader";
import {
    countEmbeddedCommits,
    saveCommitEmbedding,
} from "./git-commits/storage-git-commit-embeddings";
import { upsertCommits } from "./git-commits/storage-git-commits";
import type { EmbeddingProvider, EmbeddingPurpose } from "./memory/embedding-provider";
import { insertMemory } from "./memory/storage-memory";
import { loadAllEmbeddings, saveEmbedding } from "./memory/storage-memory-embeddings";
import { backfillMessageFtsRowidMapBatch, recordMessageFtsRowid } from "./message-fts-rowid-map";
import {
    _getShadowOverflowOwnersForTests,
    _resetProjectEmbeddingRegistryForTests,
    _setShadowBackfillNowForTests,
    _setTestProviderFactoryForProject,
    drainCommitBacklogForProject,
    embedUnembeddedCompartmentChunksForProject,
    embedUnembeddedMemoriesForProjectOutcome,
    enqueueShadowEmbeddingItems,
    flushShadowEmbeddingBacklog,
    formatShadowBackfillStall,
    getEmbeddingCoverageStatus,
    getProjectEmbeddingSnapshot,
    getShadowBackfillRemaining,
    getShadowBackfillStopReason,
    getShadowEmbeddingMeasurementCohort,
    listShadowBackfillStalls,
    markProjectLoadUntrusted,
    registerProjectEmbedding,
    registerProjectShadowEmbedding,
    sweepStaleEmbeddingIdentitiesForProject,
    unregisterProjectEmbedding,
    unregisterProjectShadowEmbedding,
} from "./project-embedding-registry";
import { recordSessionProjectIdentity } from "./session-project-storage";
import { parsePersistedShadowBackfillState } from "./shadow-backfill-state";
import { closeDatabase, openDatabase } from "./storage";

class FakeEmbeddingProvider implements EmbeddingProvider {
    readonly modelId: string;

    constructor(
        modelId: string,
        private readonly embedBatchImpl?: (
            texts: string[],
        ) => Array<Float32Array | null> | Promise<Array<Float32Array | null>>,
    ) {
        this.modelId = modelId;
    }

    async initialize(): Promise<boolean> {
        return true;
    }

    async embed(
        text: string,
        _signal?: AbortSignal,
        _purpose?: EmbeddingPurpose,
    ): Promise<Float32Array> {
        return new Float32Array([text.length, 1]);
    }

    async embedBatch(
        texts: string[],
        _signal?: AbortSignal,
        _purpose?: EmbeddingPurpose,
    ): Promise<Array<Float32Array | null>> {
        return (
            this.embedBatchImpl?.(texts) ?? texts.map((text) => new Float32Array([text.length, 1]))
        );
    }

    async dispose(): Promise<void> {}

    isLoaded(): boolean {
        return true;
    }
}

function localConfig(model: string, maxInputTokens?: number): EmbeddingConfig {
    return {
        provider: "local",
        model,
        ...(maxInputTokens === undefined ? {} : { max_input_tokens: maxInputTokens }),
    };
}

/** Two fingerprints yield two distinct Synapse shadow identities (modelIds). */
function synapseConfig(fingerprint: string): EmbeddingConfig {
    return {
        provider: "synapse",
        model: "synapse-model",
        synapse_fingerprint: fingerprint,
        synapse_table_epoch: 1,
        synapse_dims: 8,
        max_input_tokens: 8192,
    } as unknown as EmbeddingConfig;
}

function makeGitCommit(shaSeed: string, committedAtMs: number): GitCommit {
    const sha = shaSeed.padEnd(40, shaSeed);
    return {
        sha,
        shortSha: sha.slice(0, 7),
        message: `commit ${shaSeed}`,
        author: "dev@example.com",
        committedAtMs,
    };
}

function primaryModelId(projectIdentity: string): string {
    return getProjectEmbeddingSnapshot(projectIdentity)?.modelId ?? "off";
}

function primaryChunkModelId(projectIdentity: string): string {
    return getProjectEmbeddingSnapshot(projectIdentity)?.chunkModelId ?? "off";
}

/** The shadow lane's current modelId (a Synapse identity), distinct from primary. */
function shadowModelId(projectIdentity: string): string {
    return getShadowEmbeddingMeasurementCohort(projectIdentity)?.modelId ?? "off";
}

function shadowChunkModelId(projectIdentity: string): string {
    return getShadowEmbeddingMeasurementCohort(projectIdentity)?.chunkModelId ?? "off";
}

function countShadowMemoryRows(
    db: ReturnType<typeof openDatabase>,
    projectIdentity: string,
    modelId: string,
): number {
    return loadAllEmbeddings(db, projectIdentity, modelId).size;
}

describe("shadow embedding historical backfill", () => {
    const tempDirs: string[] = [];
    const originalXdgDataHome = process.env.XDG_DATA_HOME;

    function useTempDb() {
        const dir = createTestTempDirFromPath(join(tmpdir(), "shadow-backfill-"));
        tempDirs.push(dir);
        process.env.XDG_DATA_HOME = dir;
        const db = openDatabase();
        // These fixtures model upgraded stores; do not depend on startup completing synchronously.
        if (db) backfillMessageFtsRowidMapBatch(db);
        return db;
    }

    afterEach(() => {
        _resetProjectEmbeddingRegistryForTests();
        closeDatabase();
        if (originalXdgDataHome === undefined) delete process.env.XDG_DATA_HOME;
        else process.env.XDG_DATA_HOME = originalXdgDataHome;
        for (const dir of tempDirs) {
            try {
                rmSync(dir, { recursive: true, force: true, maxRetries: 10, retryDelay: 100 });
            } catch {
                /* Ignore EBUSY on Windows */
            }
        }
        tempDirs.length = 0;
    });

    function useFakeProviders(
        embedBatchImpl?: (
            config: EmbeddingConfig,
            texts: string[],
        ) => Array<Float32Array | null> | Promise<Array<Float32Array | null>>,
    ) {
        _setTestProviderFactoryForProject(
            (config) =>
                new FakeEmbeddingProvider(
                    config.provider === "local" ? config.model : "shadow",
                    embedBatchImpl ? (texts) => embedBatchImpl(config, texts) : undefined,
                ),
        );
    }

    function seedPrimaryMemories(
        db: ReturnType<typeof openDatabase>,
        projectIdentity: string,
        count: number,
    ): void {
        const modelId = primaryModelId(projectIdentity);
        for (let i = 0; i < count; i++) {
            const memory = insertMemory(db, {
                projectPath: projectIdentity,
                category: "CONSTRAINTS",
                content: `historical memory ${i}`,
            });
            saveEmbedding(db, memory.id, new Float32Array([i, 1]), modelId);
        }
    }

    async function expectOverflowRecovered(latchUntrusted: boolean): Promise<void> {
        const db = useTempDb();
        const stalled = "git:shadow-overflow-stalled";
        const busy = "git:shadow-overflow-busy";
        const started = Promise.withResolvers<void>();
        const release = Promise.withResolvers<void>();
        const recoveredBatches: string[][] = [];
        let now = Date.now();
        let recover = false;
        _setShadowBackfillNowForTests(() => now);
        useFakeProviders(async (_config, texts) => {
            if (!recover) return texts.map(() => null);
            if (texts.includes("busy memory 0")) {
                started.resolve();
                await release.promise;
            }
            if (texts.some((text) => text.startsWith("historical memory"))) {
                recoveredBatches.push(texts);
            }
            return texts.map(() => new Float32Array([1, 1]));
        });
        for (const project of [stalled, busy]) {
            registerProjectEmbedding(
                db,
                project,
                localConfig("model-primary"),
                { memoryEnabled: true, gitCommitEnabled: false },
                "/tmp/shadow-overflow",
            );
            if (project === stalled) seedPrimaryMemories(db, project, 2);
            registerProjectShadowEmbedding(
                db,
                project,
                synapseConfig("fp-overflow"),
                "/tmp/shadow-overflow",
            );
        }
        await flushShadowEmbeddingBacklog();
        expect(listShadowBackfillStalls(db, stalled)).toMatchObject([{ scope: "memory" }]);
        if (latchUntrusted) markProjectLoadUntrusted(stalled);
        const deferred = Array.from(loadAllEmbeddings(db, stalled, primaryModelId(stalled)).keys());
        recover = true;
        now += 60 * 60 * 1000;

        try {
            for (let i = 0; i <= 64; i++) {
                const memory = insertMemory(db, {
                    projectPath: busy,
                    category: "CONSTRAINTS",
                    content: `busy memory ${i}`,
                });
                saveEmbedding(db, memory.id, new Float32Array([1, 1]), primaryModelId(busy));
                enqueueShadowEmbeddingItems(busy, "memory", [String(memory.id)]);
                if (i === 0) await started.promise;
            }
            for (const id of deferred) enqueueShadowEmbeddingItems(stalled, "memory", [String(id)]);
        } finally {
            release.resolve();
            await flushShadowEmbeddingBacklog();
        }

        expect(recoveredBatches.map((batch) => [...batch].sort())).toEqual([
            ["historical memory 0", "historical memory 1"],
        ]);
        expect(countShadowMemoryRows(db, busy, shadowModelId(busy))).toBe(65);
        expect(countShadowMemoryRows(db, stalled, shadowModelId(stalled))).toBe(2);
    }

    it("caps the waiting shadow queue and takes deferred IDs from a stalled scope", async () => {
        await expectOverflowRecovered(false);
    });

    it("recovers overflow for a registered shadow lane after an untrusted load", async () => {
        await expectOverflowRecovered(true);
    });

    it("records overflow without reading or writing database state on enqueue", async () => {
        const db = useTempDb();
        const project = "git:overflow-no-storage";
        useFakeProviders();
        registerProjectEmbedding(
            db,
            project,
            localConfig("primary"),
            {
                memoryEnabled: true,
                gitCommitEnabled: false,
            },
            "/tmp/overflow-no-storage",
        );
        registerProjectShadowEmbedding(
            db,
            project,
            synapseConfig("fp-io"),
            "/tmp/overflow-no-storage",
        );
        const prepare = spyOn(db, "prepare").mockImplementation(() => {
            throw new Error("shadow storage unavailable");
        });
        try {
            expect(() =>
                enqueueShadowEmbeddingItems(project, "memory", Array(65).fill("1")),
            ).not.toThrow();
            expect(prepare).not.toHaveBeenCalled();
        } finally {
            prepare.mockRestore();
            await flushShadowEmbeddingBacklog();
        }
    });

    it("contains spill bookkeeping failure inside the scheduled worker", async () => {
        const db = useTempDb();
        const project = "git:overflow-worker-io";
        useFakeProviders();
        registerProjectEmbedding(
            db,
            project,
            localConfig("primary"),
            {
                memoryEnabled: true,
                gitCommitEnabled: false,
            },
            "/tmp/overflow-worker-io",
        );
        registerProjectShadowEmbedding(
            db,
            project,
            synapseConfig("fp-worker-io"),
            "/tmp/overflow-worker-io",
        );
        const original = db.prepare.bind(db);
        let writes = 0;
        const prepare = spyOn(db, "prepare").mockImplementation((sql) => {
            if (sql.includes("UPDATE shadow_embedding_registrations")) {
                writes += 1;
                throw new Error("shadow state write unavailable");
            }
            return original(sql);
        });
        const schedule = spyOn(globalThis, "setTimeout");
        try {
            const ids = Array.from({ length: 4_097 }, (_, index) => String(index + 1));
            expect(() => enqueueShadowEmbeddingItems(project, "memory", ids)).not.toThrow();
            expect(writes).toBe(0);
            await flushShadowEmbeddingBacklog();
            expect(writes).toBe(1);
            expect(
                schedule.mock.calls.filter(
                    ([callback, ms]) => isShadowRetryTimer(callback) && ms === 60_000,
                ),
            ).toHaveLength(1);
        } finally {
            schedule.mockRestore();
            prepare.mockRestore();
        }
    });

    it("recovers overflow behind 64 failed historical candidates while live work continues", async () => {
        const db = useTempDb();
        const project = "git:overflow-direct-progress";
        const started = Promise.withResolvers<void>();
        const release = Promise.withResolvers<void>();
        const successful = "recover only this deferred memory";
        let liveCalls = 0;
        let atRecovery: number | undefined;
        let insert: (content: string) => number;
        useFakeProviders(async (_config, texts) => {
            if (texts.some((text) => text.startsWith("busy memory"))) {
                liveCalls += 1;
                if (liveCalls === 1) {
                    started.resolve();
                    await release.promise;
                }
                if (liveCalls <= 130) {
                    const id = insert(`busy memory refill ${liveCalls}`);
                    enqueueShadowEmbeddingItems(project, "memory", [String(id)]);
                }
            }
            if (texts.includes(successful)) atRecovery = liveCalls;
            return texts.map((text) =>
                text === successful || text.startsWith("busy memory")
                    ? new Float32Array([1, 1])
                    : null,
            );
        });
        registerProjectEmbedding(
            db,
            project,
            localConfig("primary"),
            {
                memoryEnabled: true,
                gitCommitEnabled: false,
            },
            "/tmp/overflow-direct-progress",
        );
        registerProjectShadowEmbedding(
            db,
            project,
            synapseConfig("fp-direct"),
            "/tmp/overflow-direct-progress",
        );
        insert = (content: string) => {
            const row = insertMemory(db, {
                projectPath: project,
                category: "CONSTRAINTS",
                content,
            });
            saveEmbedding(db, row.id, new Float32Array([1, 1]), primaryModelId(project));
            return row.id;
        };
        seedPrimaryMemories(db, project, 64);
        const deferredId = insert(successful);
        const liveId = String(insert("busy memory"));
        enqueueShadowEmbeddingItems(project, "memory", [liveId]);
        try {
            await started.promise;
            for (let i = 0; i < 64; i++) {
                enqueueShadowEmbeddingItems(project, "memory", [
                    String(insert(`busy memory ${i}`)),
                ]);
            }
            enqueueShadowEmbeddingItems(project, "memory", [String(deferredId)]);
        } finally {
            release.resolve();
            await flushShadowEmbeddingBacklog();
        }
        expect(loadAllEmbeddings(db, project, shadowModelId(project)).has(deferredId)).toBe(true);
        expect(atRecovery).toBeDefined();
        expect(atRecovery ?? Infinity).toBeLessThanOrEqual(2);
    });

    it.each([
        "ctx_memory",
        "proactive memory",
        "commit",
        "publication",
    ] as const)("%s preserves the primary outcome when shadow state writes are unavailable", async (producer) => {
        const db = useTempDb();
        const project = "/tmp/producer-shadow-io";
        const entered = Promise.withResolvers<void>();
        const release = Promise.withResolvers<void>();
        useFakeProviders(async (config, texts) => {
            if (config.provider === "synapse" && texts.includes("hold shadow queue")) {
                entered.resolve();
                await release.promise;
            }
            return texts.map(() => new Float32Array([1, 1]));
        });
        registerProjectEmbedding(
            db,
            project,
            localConfig("primary"),
            { memoryEnabled: true, gitCommitEnabled: true },
            project,
        );
        registerProjectShadowEmbedding(db, project, synapseConfig("fp-producer-io"), project);
        const hold = insertMemory(db, {
            projectPath: project,
            category: "CONSTRAINTS",
            content: "hold shadow queue",
        });
        saveEmbedding(db, hold.id, new Float32Array([1, 1]), primaryModelId(project));
        enqueueShadowEmbeddingItems(project, "memory", [String(hold.id)]);
        const original = db.prepare.bind(db);
        let failedWrites = 0;
        const prepare = spyOn(db, "prepare").mockImplementation((sql) => {
            if (sql.includes("UPDATE shadow_embedding_registrations")) {
                failedWrites += 1;
                throw new Error("shadow state write unavailable");
            }
            return original(sql);
        });
        const clock = spyOn(Date, "now").mockReturnValue(100_000);
        try {
            await entered.promise;
            for (let i = 0; i < 64; i++) {
                enqueueShadowEmbeddingItems(project, "memory", [String(hold.id)]);
            }
            if (producer === "proactive memory") {
                insertMemory(db, {
                    projectPath: project,
                    category: "CONSTRAINTS",
                    content: "proactive primary row",
                });
                const outcome = await embedUnembeddedMemoriesForProjectOutcome(db, project, 1);
                expect(outcome).toEqual({ kind: "embedded", count: 1 });
            } else if (producer === "commit") {
                upsertCommits(db, project, [makeGitCommit("ab", 1)]);
                expect(await drainCommitBacklogForProject(db, project, 110_000)).toBe(1);
            } else if (producer === "publication") {
                const session = "ses-producer-shadow-io";
                recordSessionProjectIdentity(db, session, project);
                appendCompartments(db, session, [
                    {
                        sequence: 0,
                        startMessage: 1,
                        endMessage: 1,
                        startMessageId: "a1",
                        endMessageId: "a1",
                        title: "Published",
                        content: "Published",
                        p1: "Published",
                    },
                ]);
                const [row] = getCompartments(db, session);
                await embedAndStoreCompartmentChunks(db, session, project, [
                    {
                        id: row.id,
                        startMessage: 1,
                        endMessage: 1,
                        sourceChunkText: "[1] assistant: published content",
                    },
                ]);
                expect(
                    db
                        .prepare(
                            "SELECT 1 AS present FROM compartment_chunk_embeddings WHERE compartment_id = ? AND model_id = ?",
                        )
                        .get(row.id, primaryChunkModelId(project)),
                ).toEqual({ present: 1 });
            } else {
                const tool = createCtxMemoryTools({
                    db,
                    resolveProjectPath: () => project,
                    memoryEnabled: true,
                    embeddingEnabled: true,
                }).ctx_memory;
                const result = await tool.execute(
                    {
                        action: "write",
                        category: "CONSTRAINTS",
                        content: "saved by the memory tool",
                    },
                    { sessionID: "producer-io", agent: "general", directory: project } as never,
                );
                expect(result).toMatch(/^Saved memory \[ID: \d+\]/);
                await new Promise<void>((resolve) => setTimeout(resolve, 0));
                expect(loadAllEmbeddings(db, project, primaryModelId(project)).size).toBe(2);
            }
            expect(failedWrites).toBe(0);
        } finally {
            prepare.mockRestore();
            release.resolve();
            try {
                await flushShadowEmbeddingBacklog();
            } finally {
                clock.mockRestore();
            }
        }
    });

    it("recovers a refused row without waiting for the failed historical request budget", async () => {
        const db = useTempDb();
        const project = "git:overflow-duplicate-budget";
        const target = "row outside the failed request";
        let now = 100_000;
        _setShadowBackfillNowForTests(() => now);
        useFakeProviders((_config, texts) =>
            texts.map((text) => (text === target ? new Float32Array([1, 1]) : null)),
        );
        registerProjectEmbedding(
            db,
            project,
            localConfig("primary"),
            {
                memoryEnabled: true,
                gitCommitEnabled: false,
            },
            "/tmp/overflow-duplicate-budget",
        );
        seedPrimaryMemories(db, project, 64);
        registerProjectShadowEmbedding(
            db,
            project,
            synapseConfig("fp-budget"),
            "/tmp/overflow-duplicate-budget",
        );
        await flushShadowEmbeddingBacklog();
        now += 59_980;
        const row = insertMemory(db, {
            projectPath: project,
            category: "CONSTRAINTS",
            content: target,
        });
        saveEmbedding(db, row.id, new Float32Array([1, 1]), primaryModelId(project));
        enqueueShadowEmbeddingItems(project, "memory", Array(65).fill(String(row.id)));
        now += 20;
        await flushShadowEmbeddingBacklog();
        expect(loadAllEmbeddings(db, project, shadowModelId(project)).has(row.id)).toBe(true);
    });

    it("limits historical prefetch and does not pump from registration", async () => {
        const db = useTempDb();
        const entered = Promise.withResolvers<void>();
        const release = Promise.withResolvers<void>();
        let historicalReads = 0;
        let historicalReadsAtFirstSubmit = 0;
        let workerPhase = false;
        useFakeProviders(async (_config, texts) => {
            if (texts.includes("worker blocker")) {
                entered.resolve();
                await release.promise;
            } else if (historicalReadsAtFirstSubmit === 0) {
                historicalReadsAtFirstSubmit = historicalReads;
            }
            return texts.map(() => new Float32Array([1, 1]));
        });
        const registerPrimary = (project: string) =>
            registerProjectEmbedding(
                db,
                project,
                localConfig("primary"),
                {
                    memoryEnabled: true,
                    gitCommitEnabled: false,
                },
                "/tmp/shadow-prefetch",
            );
        const registerShadow = (project: string) =>
            registerProjectShadowEmbedding(
                db,
                project,
                synapseConfig("fp-prefetch"),
                "/tmp/shadow-prefetch",
            );
        const busy = "git:prefetch-busy";
        registerPrimary(busy);
        registerShadow(busy);
        const row = insertMemory(db, {
            projectPath: busy,
            category: "CONSTRAINTS",
            content: "worker blocker",
        });
        enqueueShadowEmbeddingItems(busy, "memory", [String(row.id)]);
        const original = db.prepare.bind(db);
        const prepare = spyOn(db, "prepare").mockImplementation((sql) => {
            if (sql.includes("ORDER BY m.id LIMIT")) historicalReads += 1;
            return original(sql);
        });
        try {
            await entered.promise;
            for (let n = 0; n < 65; n++) {
                const project = `git:prefetch-${n}`;
                registerPrimary(project);
                seedPrimaryMemories(db, project, 1);
                registerShadow(project);
            }
            expect(historicalReads).toBe(65);
            historicalReads = 0;
            workerPhase = true;
        } finally {
            release.resolve();
            await flushShadowEmbeddingBacklog();
            prepare.mockRestore();
        }
        expect(workerPhase).toBe(true);
        expect(historicalReadsAtFirstSubmit).toBe(64);
    });

    it.each([false, true])("retains scan spill with a failed first scan: %s", async (failFirst) => {
        const db = useTempDb();
        const project = "git:bounded-overflow-spill";
        const busy = "git:bounded-overflow-busy";
        const target = "spilled historical row";
        const started = Promise.withResolvers<void>();
        const release = Promise.withResolvers<void>();
        let now = 100_000;
        let targetCalls = 0;
        let arrivals = 0;
        let arrivalsAtSpill = Infinity;
        _setShadowBackfillNowForTests(() => now);
        useFakeProviders(async (_config, texts) => {
            if (texts.includes("spill blocker")) {
                started.resolve();
                await release.promise;
            }
            if (texts[0]?.startsWith("spill live") && arrivals < 130) {
                const id = probeAddMemory(db, busy, `spill live refill ${++arrivals}`);
                enqueueShadowEmbeddingItems(busy, "memory", [id]);
            }
            return texts.map((text) => {
                if (text === target) {
                    arrivalsAtSpill = Math.min(arrivalsAtSpill, arrivals);
                    if (++targetCalls === 1 && failFirst) return null;
                }
                return new Float32Array([1, 1]);
            });
        });
        registerProjectEmbedding(
            db,
            project,
            localConfig("primary"),
            {
                memoryEnabled: true,
                gitCommitEnabled: false,
            },
            "/tmp/bounded-overflow-spill",
        );
        registerProjectShadowEmbedding(
            db,
            project,
            synapseConfig("fp-spill"),
            "/tmp/bounded-overflow-spill",
        );
        const row = insertMemory(db, {
            projectPath: project,
            category: "CONSTRAINTS",
            content: target,
        });
        saveEmbedding(db, row.id, new Float32Array([1, 1]), primaryModelId(project));
        const ids = Array.from({ length: 4_096 }, (_, index) => String(100_000 + index));
        const schedule = spyOn(globalThis, "setTimeout");
        try {
            if (!failFirst) {
                probeRegister(db, busy);
                enqueueShadowEmbeddingItems(busy, "memory", [
                    probeAddMemory(db, busy, "spill blocker"),
                ]);
                await started.promise;
                for (let i = 0; i < 64; i++) {
                    enqueueShadowEmbeddingItems(busy, "memory", [
                        probeAddMemory(db, busy, `spill live ${i}`),
                    ]);
                }
            }
            enqueueShadowEmbeddingItems(project, "memory", [...ids, String(row.id)]);
            release.resolve();
            await flushShadowEmbeddingBacklog();
            expect(targetCalls).toBe(1);
            if (!failFirst) {
                expect(arrivals).toBe(130);
                expect(arrivalsAtSpill).toBeLessThan(130);
            }
            if (failFirst) {
                expect(loadAllEmbeddings(db, project, shadowModelId(project)).has(row.id)).toBe(
                    false,
                );
                const timerIndex = schedule.mock.calls.findIndex(
                    ([callback, ms]) => isShadowRetryTimer(callback) && ms === 3_600_000,
                );
                expect(timerIndex).toBeGreaterThanOrEqual(0);
                clearTimeout(schedule.mock.results[timerIndex].value);
                now += 3_600_000;
                Reflect.apply(schedule.mock.calls[timerIndex][0], undefined, []);
                await flushShadowEmbeddingBacklog();
            }
            expect(loadAllEmbeddings(db, project, shadowModelId(project)).has(row.id)).toBe(true);
            expect(targetCalls).toBe(failFirst ? 2 : 1);
        } finally {
            release.resolve();
            schedule.mockRestore();
        }
    });

    it("finds overflow in a pending scope without resetting its backfill progress", async () => {
        const db = useTempDb();
        const project = "git:shadow-overflow-pending";
        const started = Promise.withResolvers<void>();
        const release = Promise.withResolvers<void>();
        const recoveredBatches: string[][] = [];
        useFakeProviders(async (_config, texts) => {
            if (texts.includes("historical memory 0")) {
                started.resolve();
                await release.promise;
            }
            if (texts.some((text) => text.startsWith("overflow memory"))) {
                recoveredBatches.push(texts);
            }
            return texts.map(() => new Float32Array([1, 1]));
        });
        registerProjectEmbedding(
            db,
            project,
            localConfig("model-primary"),
            { memoryEnabled: true, gitCommitEnabled: false },
            "/tmp/shadow-overflow-pending",
        );
        seedPrimaryMemories(db, project, 1);
        registerProjectShadowEmbedding(
            db,
            project,
            synapseConfig("fp-overflow-pending"),
            "/tmp/shadow-overflow-pending",
        );

        try {
            await started.promise;
            const overflow: string[] = [];
            for (let i = 0; i < 66; i++) {
                const memory = insertMemory(db, {
                    projectPath: project,
                    category: "CONSTRAINTS",
                    content: i < 64 ? `queued memory ${i}` : `overflow memory ${i}`,
                });
                saveEmbedding(db, memory.id, new Float32Array([1, 1]), primaryModelId(project));
                const id = String(memory.id);
                if (i < 64) enqueueShadowEmbeddingItems(project, "memory", [id]);
                else overflow.push(id);
            }
            const writeCount = db.prepare("SELECT total_changes() AS count");
            const beforeOverflow = writeCount.get();
            for (const id of overflow) enqueueShadowEmbeddingItems(project, "memory", [id]);
            expect(writeCount.get()).toEqual(beforeOverflow);
        } finally {
            release.resolve();
            await flushShadowEmbeddingBacklog();
        }

        expect(recoveredBatches.map((batch) => [...batch].sort())).toEqual([
            ["overflow memory 64", "overflow memory 65"],
        ]);
        expect(countShadowMemoryRows(db, project, shadowModelId(project))).toBe(67);
        expect(listShadowBackfillStalls(db, project)).toEqual([]);
    });

    async function expectDeferredRetryBound(changing: boolean): Promise<void> {
        const db = useTempDb();
        const project = "git:shadow-overflow-rate-limit";
        let shadowCalls = 0;
        _setShadowBackfillNowForTests(() => 100_000);
        useFakeProviders((_config, texts) => {
            shadowCalls += 1;
            return texts.map(() => null);
        });
        registerProjectEmbedding(
            db,
            project,
            localConfig("model-primary"),
            { memoryEnabled: true, gitCommitEnabled: false },
            "/tmp/shadow-overflow-rate-limit",
        );
        registerProjectShadowEmbedding(
            db,
            project,
            synapseConfig("fp-rate-limit"),
            "/tmp/shadow-overflow-rate-limit",
        );
        const first = insertMemory(db, {
            projectPath: project,
            category: "CONSTRAINTS",
            content: "first deferred row",
        });
        saveEmbedding(db, first.id, new Float32Array([1, 1]), primaryModelId(project));
        const schedule = spyOn(globalThis, "setTimeout");
        try {
            enqueueShadowEmbeddingItems(project, "memory", Array(65).fill(String(first.id)));
            await flushShadowEmbeddingBacklog();
            for (let i = 0; i < 5; i++) {
                const memory = changing
                    ? insertMemory(db, {
                          projectPath: project,
                          category: "CONSTRAINTS",
                          content: `new overflow row ${i}`,
                      })
                    : first;
                if (changing) {
                    saveEmbedding(db, memory.id, new Float32Array([1, 1]), primaryModelId(project));
                }
                enqueueShadowEmbeddingItems(project, "memory", Array(65).fill(String(memory.id)));
                await flushShadowEmbeddingBacklog();
            }
            expect(shadowCalls).toBe(1);
            expect(
                schedule.mock.calls
                    .filter(([callback]) => isShadowRetryTimer(callback))
                    .map(([, ms]) => ms),
            ).toEqual([3_600_000]);
        } finally {
            schedule.mockRestore();
        }
        expect(getShadowBackfillRemaining(db, project).memory).toBe(changing ? 6 : 1);
    }

    async function expectDeferredTurn(budget: "row limit" | "wall clock") {
        const db = useTempDb();
        const live = "git:pass-turn-live";
        const deferred = "git:pass-turn-deferred";
        const target = "deferred across passes";
        const entered = Promise.withResolvers<void>();
        const release = Promise.withResolvers<void>();
        let clock = 100_000;
        let liveCalls = 0;
        let liveCallsAtTarget = Infinity;
        const queued: string[][] = [];
        useFakeProviders(async (_config, texts) => {
            if (texts.includes(target)) {
                liveCallsAtTarget = liveCalls;
            } else {
                liveCalls += 1;
                if (liveCalls === 1) {
                    entered.resolve();
                    await release.promise;
                }
                const next = queued.shift();
                if (next) enqueueShadowEmbeddingItems(live, "memory", next);
                if (budget === "wall clock") clock += 2_000;
            }
            return texts.map(() => new Float32Array([1, 1]));
        });
        probeRegister(db, live);
        probeRegister(db, deferred);
        const size = budget === "row limit" ? 64 : 1;
        const batch = (n: number) =>
            Array.from({ length: size }, (_, index) =>
                probeAddMemory(db, live, `live turn ${n} row ${index}`),
            );
        const first = batch(0);
        const second = batch(1);
        const id = probeAddMemory(db, deferred, target);
        queued.push(batch(2), batch(3), batch(4));
        const now = spyOn(Date, "now").mockImplementation(() => clock);
        try {
            enqueueShadowEmbeddingItems(live, "memory", first);
            await entered.promise;
            enqueueShadowEmbeddingItems(live, "memory", second);
            enqueueShadowEmbeddingItems(deferred, "memory", Array(65).fill(id));
        } finally {
            release.resolve();
            try {
                await flushShadowEmbeddingBacklog();
            } finally {
                now.mockRestore();
            }
        }
        expect(liveCalls).toBe(5);
        expect(liveCallsAtTarget).toBe(1);
        const vectors = loadAllEmbeddings(db, deferred, shadowModelId(deferred));
        expect(vectors.has(Number(id))).toBe(true);
    }

    async function expectHistoricalSpill(mode: "healthy" | "partial reply") {
        const db = useTempDb();
        const project = "git:spill-owned-ids";
        const busy = "git:spill-owned-busy";
        const held = Promise.withResolvers<void>();
        const release = Promise.withResolvers<void>();
        const retryText = "spill input 0";
        let retryTextCalls = 0;
        const submissions: string[][] = [];
        _setShadowBackfillNowForTests(() => 100_000);
        useFakeProviders(async (_config, texts) => {
            if (texts.includes("spill owned blocker")) {
                held.resolve();
                await release.promise;
            }
            if (texts.some((text) => text.startsWith("spill input"))) {
                submissions.push([...texts]);
            }
            return texts.map((text) => {
                if (text === retryText) {
                    retryTextCalls += 1;
                    if (mode === "partial reply") return null;
                }
                return new Float32Array([1, 1]);
            });
        });
        probeRegister(db, project);
        probeRegister(db, busy);
        const insert = db.transaction(() => {
            return Array.from({ length: 4_097 }, (_, index) =>
                probeAddMemory(db, project, `spill input ${index}`),
            );
        });
        const ids = insert.immediate();
        const blocker = probeAddMemory(db, busy, "spill owned blocker");
        const live = probeAddMemory(db, project, "spill input already queued");
        const schedule = spyOn(globalThis, "setTimeout");
        try {
            enqueueShadowEmbeddingItems(busy, "memory", [blocker]);
            await held.promise;
            enqueueShadowEmbeddingItems(project, "memory", ids);
            for (let i = 0; i < 4; i++) {
                const filler = probeAddMemory(db, busy, `spill live filler ${i}`);
                enqueueShadowEmbeddingItems(busy, "memory", [filler]);
            }
            enqueueShadowEmbeddingItems(project, "memory", [live]);
            release.resolve();
            await flushShadowEmbeddingBacklog();
            const vectors = loadAllEmbeddings(db, project, shadowModelId(project));
            const retries = schedule.mock.calls.filter(
                ([callback, delay]) => isShadowRetryTimer(callback) && delay === 3_600_000,
            );
            if (mode === "healthy") {
                expect(retries).toEqual([]);
                expect(vectors.size).toBe(4_098);
                expect(submissions.flat().filter((text) => text === "spill input 64")).toHaveLength(
                    1,
                );
            } else {
                expect(retryTextCalls).toBe(1);
                expect(vectors.has(Number(ids[0]))).toBe(false);
                expect(retries).toHaveLength(1);
            }
            expect(vectors.has(Number(ids[4_096]))).toBe(true);
            expect(
                submissions.flat().filter((text) => text === "spill input already queued"),
            ).toHaveLength(1);
        } finally {
            release.resolve();
            schedule.mockRestore();
        }
    }

    it("gives deferred work a turn across the row limit", async () => {
        await expectDeferredTurn("row limit");
    });

    it("gives deferred work a turn across the wall clock limit", async () => {
        await expectDeferredTurn("wall clock");
    });

    it("keeps deferred IDs out of historical spill with a healthy provider", async () => {
        await expectHistoricalSpill("healthy");
    });

    it("keeps deferred IDs out of historical spill with a partial reply", async () => {
        await expectHistoricalSpill("partial reply");
    });

    const spillFiller = Array.from({ length: 4_096 }, (_, index) => String(1_000_000 + index));

    function isShadowRetryTimer(callback: unknown): boolean {
        return typeof callback === "function" && callback.name === "wake";
    }

    function useReviewClock() {
        let now = 100_000;
        const schedule = spyOn(globalThis, "setTimeout");
        let cursor = 0;
        _setShadowBackfillNowForTests(() => now);
        const wakeRetry = () => {
            const index = schedule.mock.calls.findIndex(
                ([callback], i) => i >= cursor && isShadowRetryTimer(callback),
            );
            expect(index).toBeGreaterThanOrEqual(0);
            cursor = index + 1;
            now += Number(schedule.mock.calls[index][1]);
            clearTimeout(schedule.mock.results[index].value);
            Reflect.apply(schedule.mock.calls[index][0], undefined, []);
        };
        return {
            now: () => now,
            latestRetry: () =>
                schedule.mock.calls.findLastIndex(([callback]) => isShadowRetryTimer(callback)),
            delay: (index: number) => Number(schedule.mock.calls[index]?.[1]),
            timer: (index: number) => schedule.mock.results[index]?.value,
            delays: () =>
                schedule.mock.calls.flatMap(([callback, delay]) =>
                    isShadowRetryTimer(callback) ? [Number(delay)] : [],
                ),
            wakeRetry,
            async advanceRetry() {
                wakeRetry();
                await flushShadowEmbeddingBacklog();
            },
            restore: () => schedule.mockRestore(),
        };
    }

    it("does not run a retry during a flush even when new live work starts the worker", async () => {
        const db = useTempDb();
        const project = "git:flush-retry-and-live-work";
        const clock = useReviewClock();
        let retryRowRequests = 0;
        useFakeProviders((_config, texts) => {
            if (texts.includes("flush retry row") && ++retryRowRequests === 1) return [];
            return texts.map(() => new Float32Array([1, 1]));
        });
        probeRegister(db, project);
        const id = probeAddMemory(db, project, "flush retry row");
        try {
            enqueueShadowEmbeddingItems(project, "memory", Array(65).fill(id));
            const requestsByPass: number[] = [];
            let woke = false;
            await flushShadowEmbeddingBacklog(project, () => {
                requestsByPass.push(retryRowRequests);
                if (!woke && retryRowRequests === 1) {
                    woke = true;
                    clock.wakeRetry();
                    enqueueShadowEmbeddingItems(project, "memory", [
                        probeAddMemory(db, project, "live row during flush"),
                    ]);
                }
            });
            await flushShadowEmbeddingBacklog();
            expect(requestsByPass).not.toContain(2);
            expect(retryRowRequests).toBe(2);
        } finally {
            clock.restore();
        }
    });

    it("keeps the stall outcome when another spill arrives during a pending scan", async () => {
        const db = useTempDb();
        const project = "git:spill-during-pending-scan";
        const requests: string[][] = [];
        useFakeProviders((_config, texts) => {
            requests.push(texts);
            if (requests.length === 1) {
                const next = probeAddMemory(db, project, "spill queued during historical request");
                enqueueShadowEmbeddingItems(project, "memory", [...spillFiller, next]);
                return [];
            }
            return texts.map(() => new Float32Array([1, 1]));
        });
        probeRegister(db, project);
        const first = probeAddMemory(db, project, "first pending scan row");
        enqueueShadowEmbeddingItems(project, "memory", [...spillFiller, first]);
        await flushShadowEmbeddingBacklog();
        expect(requests).toEqual([["first pending scan row"]]);
        expect(getShadowBackfillStopReason(project, "memory")).toBe("stalled_no_progress");
    });

    for (const previous of ["historical spill", "deferred-only batch"] as const) {
        it(`releases a finished ${previous} scope's place in the deferred queue`, async () => {
            const db = useTempDb();
            const finished = "git:finished-deferred-scope";
            const other = "git:new-deferred-scope";
            const requests: string[] = [];
            useFakeProviders((_config, texts) => {
                requests.push(...texts);
                return texts.map(() => new Float32Array([1, 1]));
            });
            probeRegister(db, finished);
            probeRegister(db, other);
            const first = probeAddMemory(db, finished, "first row in finished scope");
            enqueueShadowEmbeddingItems(
                finished,
                "memory",
                previous === "historical spill" ? [...spillFiller, first] : Array(65).fill(first),
            );
            await flushShadowEmbeddingBacklog();

            for (const [project, text] of [
                [other, "new scope submitted first"],
                [finished, "finished scope submitted second"],
            ]) {
                const id = probeAddMemory(db, project, text);
                enqueueShadowEmbeddingItems(project, "memory", Array(65).fill(id));
            }
            await flushShadowEmbeddingBacklog();
            expect(requests).toEqual([
                "first row in finished scope",
                "new scope submitted first",
                "finished scope submitted second",
            ]);
        });
    }

    it("stalls on a duplicate budget refusal even if the spill candidates change", async () => {
        const db = useTempDb();
        const project = "git:spill-budget-cohort-change";
        const clock = useReviewClock();
        const requests: string[][] = [];
        useFakeProviders((_config, texts) => {
            requests.push(texts);
            return requests.length === 1 ? [] : texts.map(() => new Float32Array([1, 1]));
        });
        probeRegister(db, project);
        const first = probeAddMemory(db, project, "previously submitted spill row");
        let changed = false;
        const log = spyOn(logger, "log").mockImplementation((message) => {
            if (message.includes(`[shadow] skipped duplicate memory batch for ${project};`)) {
                probeAddMemory(db, project, "row produced during duplicate refusal");
                changed = true;
            }
        });
        try {
            enqueueShadowEmbeddingItems(project, "memory", [first]);
            await flushShadowEmbeddingBacklog();
            enqueueShadowEmbeddingItems(project, "memory", [...spillFiller, first]);
            await flushShadowEmbeddingBacklog();
            expect(changed).toBe(true);
            expect(requests).toEqual([["previously submitted spill row"]]);
            expect(listShadowBackfillStalls(db, project)).toMatchObject([
                { scope: "memory", writeRefusalReason: "duplicate_submission_budget" },
            ]);
        } finally {
            log.mockRestore();
            clock.restore();
        }
    });

    for (const liveFailure of ["empty reply", "throw"] as const) {
        it(`does not stall the spill scan after a live ${liveFailure}`, async () => {
            const db = useTempDb();
            const project = "git:live-failure-during-spill";
            const started = Promise.withResolvers<void>();
            const release = Promise.withResolvers<void>();
            const requests: string[] = [];
            const blocker = "live failure blocker";
            const live = "live request with no vectors";
            const historical = "historical row added during live request";
            useFakeProviders(async (_config, texts) => {
                requests.push(...texts);
                if (texts.includes(blocker)) {
                    started.resolve();
                    await release.promise;
                }
                if (texts.includes(live)) {
                    probeAddMemory(db, project, historical);
                    if (liveFailure === "throw") throw new Error("live request failed");
                    return [];
                }
                return texts.map(() => new Float32Array([1, 1]));
            });
            probeRegister(db, project);
            try {
                enqueueShadowEmbeddingItems(project, "memory", [
                    probeAddMemory(db, project, blocker),
                ]);
                await started.promise;
                const id = probeAddMemory(db, project, live);
                enqueueShadowEmbeddingItems(project, "memory", [...spillFiller, id]);
                enqueueShadowEmbeddingItems(project, "memory", [id]);
                release.resolve();
                await flushShadowEmbeddingBacklog();
                expect(requests).toEqual([blocker, live, historical]);
            } finally {
                release.resolve();
            }
        });
    }

    it("starts with live work after the last lane retires during a request", async () => {
        const db = useTempDb();
        const project = "git:retired-during-live-request";
        const started = Promise.withResolvers<void>();
        const release = Promise.withResolvers<void>();
        const requests: string[] = [];
        useFakeProviders(async (_config, texts) => {
            requests.push(...texts);
            if (texts.includes("live row under retiring lane")) {
                started.resolve();
                await release.promise;
            }
            return texts.map(() => new Float32Array([1, 1]));
        });
        probeRegister(db, project);
        try {
            const retired = probeAddMemory(db, project, "live row under retiring lane");
            enqueueShadowEmbeddingItems(project, "memory", [retired]);
            await started.promise;
            unregisterProjectShadowEmbedding(project);
            release.resolve();
            await flushShadowEmbeddingBacklog();

            // Register a different project so the retired row cannot arm backfill.
            const next = "git:first-turn-of-next-lane";
            probeRegister(db, next);
            const deferred = probeAddMemory(db, next, "deferred row under new lane");
            const live = probeAddMemory(db, next, "live row under new lane");
            enqueueShadowEmbeddingItems(next, "memory", Array(65).fill(deferred));
            enqueueShadowEmbeddingItems(next, "memory", [live]);
            await flushShadowEmbeddingBacklog();
            expect(requests).toEqual([
                "live row under retiring lane",
                "live row under new lane",
                "deferred row under new lane",
            ]);
        } finally {
            release.resolve();
        }
    });

    it("logs a new spill stall after a historical write makes progress", async () => {
        const db = useTempDb();
        const project = "git:spill-stall-after-progress";
        const clock = useReviewClock();
        const stalls: string[] = [];
        const log = spyOn(logger, "log").mockImplementation((message) => {
            if (
                message.includes(
                    `[shadow] backfill scope memory for ${project} retired without progress`,
                )
            ) {
                stalls.push(message);
            }
        });
        let requests = 0;
        useFakeProviders((_config, texts) => {
            if (++requests !== 2) return [];
            probeAddMemory(db, project, "spill row produced during recovery");
            return texts.map(() => new Float32Array([1, 1]));
        });
        probeRegister(db, project);
        const first = probeAddMemory(db, project, "spill row that succeeds on retry");
        try {
            enqueueShadowEmbeddingItems(project, "memory", [...spillFiller, first]);
            await flushShadowEmbeddingBacklog();
            expect(stalls).toHaveLength(1);
            await clock.advanceRetry();
            expect(requests).toBe(3);
            expect(loadAllEmbeddings(db, project, shadowModelId(project)).has(Number(first))).toBe(
                true,
            );
            expect(stalls).toHaveLength(2);
        } finally {
            log.mockRestore();
            clock.restore();
        }
    });

    it("keeps a deferred scope's place while its registration scan is pending", async () => {
        const db = useTempDb();
        const project = "git:deferred-with-registration-scan";
        const other = "git:deferred-arriving-during-registration-scan";
        const requests: string[] = [];
        useFakeProviders((_config, texts) => {
            requests.push(...texts);
            if (texts.includes("registration scan row")) {
                for (const [owner, text] of [
                    [other, "other scope queued during scan"],
                    [project, "same scope queued during scan"],
                ]) {
                    const id = probeAddMemory(db, owner, text);
                    enqueueShadowEmbeddingItems(owner, "memory", Array(65).fill(id));
                }
            }
            return texts.map(() => new Float32Array([1, 1]));
        });
        probeRegister(db, project);
        probeRegister(db, other);
        probeAddMemory(db, project, "registration scan row");
        const deferred = probeAddMemory(db, project, "deferred row before registration scan");
        probeRegister(db, project);
        enqueueShadowEmbeddingItems(project, "memory", Array(65).fill(deferred));
        await flushShadowEmbeddingBacklog();
        expect(requests).toEqual([
            "deferred row before registration scan",
            "registration scan row",
            "same scope queued during scan",
            "other scope queued during scan",
        ]);
    });

    it("waits for the retry timer before resending just the unwritten live row", async () => {
        const db = useTempDb();
        const project = "git:partial-live-retry-timer";
        const started = Promise.withResolvers<void>();
        const release = Promise.withResolvers<void>();
        const clock = useReviewClock();
        const target = "unwritten row from live batch";
        const neighbor = "written row from live batch";
        const targetRequests: string[][] = [];
        useFakeProviders(async (_config, texts) => {
            if (texts.includes("partial live retry blocker")) {
                started.resolve();
                await release.promise;
            }
            if (texts.includes(target)) targetRequests.push(texts);
            return texts.map((text) =>
                text === target && texts.includes(neighbor) ? null : new Float32Array([1, 1]),
            );
        });
        probeRegister(db, project);
        const blocker = probeAddMemory(db, project, "partial live retry blocker");
        try {
            enqueueShadowEmbeddingItems(project, "memory", [blocker]);
            await started.promise;
            const id = probeAddMemory(db, project, target);
            const written = probeAddMemory(db, project, neighbor);
            enqueueShadowEmbeddingItems(project, "memory", [...spillFiller, id]);
            enqueueShadowEmbeddingItems(project, "memory", [id, written]);
            release.resolve();
            await flushShadowEmbeddingBacklog();
            // Only identical batches count as duplicates. Without the timer, the
            // provider would receive the smaller batch as soon as the worker retries.
            expect(targetRequests).toEqual([[target, neighbor]]);
            await clock.advanceRetry();
            expect(targetRequests).toEqual([[target, neighbor], [target]]);
        } finally {
            release.resolve();
            clock.restore();
        }
    });

    it("does not credit an old lane's write to the live retry owner after rotation", async () => {
        const db = useTempDb();
        const project = "git:rotate-after-live-write";
        const busy = "git:before-live-write";
        const started = Promise.withResolvers<void>();
        const release = Promise.withResolvers<void>();
        const clock = useReviewClock();
        useFakeProviders(async (_config, texts) => {
            if (texts.includes("before rotation blocker")) {
                started.resolve();
                await release.promise;
                return [];
            }
            return texts.map(() => new Float32Array([1, 1]));
        });
        probeRegister(db, project);
        probeRegister(db, busy);
        const oldModel = shadowModelId(project);
        const blocker = probeAddMemory(db, busy, "before rotation blocker");
        const target = probeAddMemory(db, project, "written just before rotation");
        const prepare = db.prepare.bind(db);
        let rotated = false;
        const stub = spyOn(db, "prepare").mockImplementation((sql) => {
            if (sql.includes("INSERT INTO memory_embeddings") && sql.includes("normalized_hash")) {
                // Rotate after the guarded SQLite write but before the worker consumes its result.
                queueMicrotask(() => {
                    registerProjectShadowEmbedding(
                        db,
                        project,
                        synapseConfig("fp-after-live-write"),
                        "/tmp/review-shadow",
                    );
                    // Park historical work so only the live retry owner can recover the row.
                    markProjectLoadUntrusted(project);
                    rotated = true;
                });
            }
            return prepare(sql);
        });
        try {
            enqueueShadowEmbeddingItems(busy, "memory", [blocker]);
            await started.promise;
            enqueueShadowEmbeddingItems(project, "memory", [...spillFiller, target]);
            enqueueShadowEmbeddingItems(project, "memory", [target]);
            release.resolve();
            await flushShadowEmbeddingBacklog();
            expect(rotated).toBe(true);
            expect(loadAllEmbeddings(db, project, oldModel).has(Number(target))).toBe(true);
            if (clock.latestRetry() >= 0) await clock.advanceRetry();
            expect(loadAllEmbeddings(db, project, shadowModelId(project)).has(Number(target))).toBe(
                true,
            );
        } finally {
            release.resolve();
            stub.mockRestore();
            clock.restore();
        }
    });

    it("closing guard: a failing candidate read waits on the scoped retry", async () => {
        const db = useTempDb();
        const project = "git:closing-pump-error";
        const vt = useReviewClock();
        const unrelatedTimer = setTimeout(() => {}, 2_000);
        useFakeProviders();
        probeRegister(db, project);
        const id = probeAddMemory(db, project, "pump error row");
        const prepare = db.prepare.bind(db);
        let attempts = 0;
        const stub = spyOn(db, "prepare").mockImplementation((sql) => {
            if (sql.includes("ORDER BY m.id LIMIT") && ++attempts === 1)
                throw new Error("candidate read failed");
            return prepare(sql);
        });
        try {
            enqueueShadowEmbeddingItems(project, "memory", [...spillFiller, id]);
            const outcome = await flushShadowEmbeddingBacklog().then(
                () => undefined,
                (error: unknown) => error,
            );
            expect(outcome).toBeUndefined();
            expect(attempts).toBe(1);
            expect(vt.delays()).toEqual([60_000]);
            await vt.advanceRetry();
            expect(loadAllEmbeddings(db, project, shadowModelId(project)).has(Number(id))).toBe(
                true,
            );
        } finally {
            clearTimeout(unrelatedTimer);
            stub.mockRestore();
            vt.restore();
        }
    });

    it("closing guard: the ledger budget expires before a deferred request retries", async () => {
        const db = useTempDb();
        const project = "git:closing-budget";
        const vt = useReviewClock();
        let calls = 0;
        useFakeProviders((_config, texts) => {
            if (++calls === 1) throw new Error("provider unavailable");
            return texts.map(() => new Float32Array([1, 1]));
        });
        probeRegister(db, project);
        const id = probeAddMemory(db, project, "budget row");
        try {
            enqueueShadowEmbeddingItems(project, "memory", Array(65).fill(id));
            await flushShadowEmbeddingBacklog();
            expect(vt.delays()).toEqual([60_000]);
            expect(vt.timer(vt.latestRetry()).hasRef()).toBe(false);
            await vt.advanceRetry();
            expect(calls).toBe(1);
            expect(vt.delays()).toEqual([60_000, 3_540_000]);
            await vt.advanceRetry();
            expect(calls).toBe(2);
        } finally {
            vt.restore();
        }
    });

    it("closing guard: registration does not bypass a waiting retry", async () => {
        const db = useTempDb();
        const project = "git:closing-registration";
        const vt = useReviewClock();
        let calls = 0;
        useFakeProviders((_config, texts) =>
            ++calls === 1 ? [] : texts.map(() => new Float32Array([1, 1])),
        );
        probeRegister(db, project);
        const older = probeAddMemory(db, project, "never refused row");
        const id = probeAddMemory(db, project, "refused row with timer");
        try {
            enqueueShadowEmbeddingItems(project, "memory", Array(65).fill(id));
            await flushShadowEmbeddingBacklog();
            probeRegister(db, project);
            await flushShadowEmbeddingBacklog();
            expect(calls).toBe(1);
            await vt.advanceRetry();
            const vectors = loadAllEmbeddings(db, project, shadowModelId(project));
            expect(vectors.has(Number(id))).toBe(true);
            expect(vectors.has(Number(older))).toBe(false);
        } finally {
            vt.restore();
        }
    });

    for (const event of ["disable memory", "rotate lane", "unregister lane"] as const) {
        it(`closing guard: a deferred turn respects ${event}`, async () => {
            const db = useTempDb();
            const project = "git:closing-deferred-lifecycle";
            const entered = Promise.withResolvers<void>();
            const release = Promise.withResolvers<void>();
            const vt = useReviewClock();
            let calls = 0;
            useFakeProviders(async () => {
                if (++calls === 1) {
                    entered.resolve();
                    await release.promise;
                }
                return [];
            });
            probeRegister(db, project);
            const id = probeAddMemory(db, project, "deferred lifecycle row");
            try {
                if (event === "disable memory") probeRegister(db, project, false);
                enqueueShadowEmbeddingItems(project, "memory", Array(65).fill(id));
                if (event !== "disable memory") {
                    await entered.promise;
                    if (event === "unregister lane") unregisterProjectShadowEmbedding(project);
                    else
                        registerProjectShadowEmbedding(
                            db,
                            project,
                            synapseConfig("fp-rotated"),
                            "/tmp/review-shadow",
                        );
                }
                release.resolve();
                await flushShadowEmbeddingBacklog();
                expect(calls).toBe(
                    event === "disable memory" ? 0 : event === "rotate lane" ? 2 : 1,
                );
                expect(vt.delays()).toEqual(event === "rotate lane" ? [3_600_000] : []);
            } finally {
                release.resolve();
                vt.restore();
            }
        });
    }

    for (const lane of ["shadow", "project"] as const) {
        it(`closing guard: a new live turn starts after ${lane} unregister`, async () => {
            const db = useTempDb();
            const project = "git:closing-fresh-turn";
            const seen: string[] = [];
            useFakeProviders((_config, texts) => {
                seen.push(...texts);
                return texts.map(() => new Float32Array([1, 1]));
            });
            probeRegister(db, project);
            enqueueShadowEmbeddingItems(project, "memory", [
                probeAddMemory(db, project, "retired live row"),
            ]);
            await flushShadowEmbeddingBacklog();
            if (lane === "shadow") unregisterProjectShadowEmbedding(project);
            else await unregisterProjectEmbedding(project);
            probeRegister(db, project);
            enqueueShadowEmbeddingItems(
                project,
                "memory",
                Array(65).fill(probeAddMemory(db, project, "new deferred row")),
            );
            enqueueShadowEmbeddingItems(project, "memory", [
                probeAddMemory(db, project, "new live row"),
            ]);
            await flushShadowEmbeddingBacklog();
            expect(seen).toEqual(["retired live row", "new live row", "new deferred row"]);
        });
    }

    it("closing guard: the historical pump leaves the in-progress live ID to its owner", async () => {
        const db = useTempDb();
        const project = "git:closing-in-progress";
        const held = Promise.withResolvers<void>();
        const release = Promise.withResolvers<void>();
        const sent: string[] = [];
        useFakeProviders(async (_config, texts) => {
            if (texts.includes("close pump blocker")) {
                held.resolve();
                await release.promise;
            }
            sent.push(...texts);
            return texts.map(() => new Float32Array([1, 1]));
        });
        probeRegister(db, project);
        const blocker = probeAddMemory(db, project, "close pump blocker");
        const id = probeAddMemory(db, project, "live owner row");
        const neighbor = insertMemory(db, {
            projectPath: project,
            category: "CONSTRAINTS",
            content: "live-only neighbor",
        });
        try {
            enqueueShadowEmbeddingItems(project, "memory", [blocker]);
            await held.promise;
            enqueueShadowEmbeddingItems(project, "memory", [...spillFiller, id]);
            enqueueShadowEmbeddingItems(project, "memory", [id, String(neighbor.id)]);
            release.resolve();
            await flushShadowEmbeddingBacklog();
            expect(sent.filter((text) => text === "live owner row")).toHaveLength(1);
        } finally {
            release.resolve();
        }
    });

    it("closing guard: a live owner cannot recover into an explicitly replaced scope", async () => {
        const db = useTempDb();
        const project = "git:closing-replaced-owner";
        const held = Promise.withResolvers<void>();
        const release = Promise.withResolvers<void>();
        const vt = useReviewClock();
        let retired = false;
        useFakeProviders(async (_config, texts) => {
            if (texts.includes("replace live owner") && !retired) {
                retired = true;
                unregisterProjectShadowEmbedding(project);
                registerProjectShadowEmbedding(
                    db,
                    project,
                    synapseConfig("fp-replacement"),
                    "/tmp/review-shadow",
                );
                return [];
            }
            if (texts.includes("close owner blocker")) {
                held.resolve();
                await release.promise;
            }
            return texts.map(() => new Float32Array([1, 1]));
        });
        probeRegister(db, project);
        const blocker = probeAddMemory(db, project, "close owner blocker");
        const id = probeAddMemory(db, project, "replace live owner");
        try {
            enqueueShadowEmbeddingItems(project, "memory", [blocker]);
            await held.promise;
            enqueueShadowEmbeddingItems(project, "memory", [...spillFiller, id]);
            enqueueShadowEmbeddingItems(project, "memory", [id]);
            release.resolve();
            await flushShadowEmbeddingBacklog();
            expect(retired).toBe(true);
            expect(vt.delays()).toEqual([]);
            expect(loadAllEmbeddings(db, project, shadowModelId(project)).has(Number(id))).toBe(
                true,
            );
        } finally {
            release.resolve();
            vt.restore();
        }
    });

    it("closing guard: a spill stall waits for a live candidate excluded by the pump", async () => {
        const db = useTempDb();
        const project = "git:closing-stall-live-owner";
        let statusAtLiveRequest: string | undefined;
        let liveCalls = 0;
        useFakeProviders((_config, texts) => {
            if (texts.includes("unavailable historical row")) {
                const live = probeAddMemory(db, project, "live while stall pending");
                enqueueShadowEmbeddingItems(project, "memory", [live]);
                return [];
            }
            liveCalls++;
            statusAtLiveRequest = getShadowBackfillStopReason(project, "memory");
            return texts.map(() => new Float32Array([1, 1]));
        });
        probeRegister(db, project);
        const id = probeAddMemory(db, project, "unavailable historical row");
        enqueueShadowEmbeddingItems(project, "memory", [...spillFiller, id]);
        await flushShadowEmbeddingBacklog();
        expect(liveCalls).toBe(1);
        expect(statusAtLiveRequest).toBeUndefined();
        expect(getShadowBackfillStopReason(project, "memory")).toBe("stalled_no_progress");
    });

    it("closing guard: a vanished live candidate does not start a deferred timer", async () => {
        const db = useTempDb();
        const project = "git:closing-vanished-live";
        const held = Promise.withResolvers<void>();
        const release = Promise.withResolvers<void>();
        const vt = useReviewClock();
        useFakeProviders(async (_config, texts) => {
            if (texts.includes("vanished live blocker")) {
                held.resolve();
                await release.promise;
            }
            return texts.map(() => new Float32Array([1, 1]));
        });
        probeRegister(db, project);
        const blocker = probeAddMemory(db, project, "vanished live blocker");
        try {
            enqueueShadowEmbeddingItems(project, "memory", [blocker]);
            await held.promise;
            enqueueShadowEmbeddingItems(project, "memory", [...spillFiller, "9999998"]);
            enqueueShadowEmbeddingItems(project, "memory", ["9999998"]);
            release.resolve();
            await flushShadowEmbeddingBacklog();
            expect(vt.delays()).toEqual([]);
        } finally {
            release.resolve();
            vt.restore();
        }
    });

    it("bounds failed overflow retries per minute and logs the stall one time", async () => {
        const db = useTempDb();
        const project = "git:closing-overflow-bound";
        const vt = useReviewClock();
        const start = vt.now();
        const calls = new Map<number, number>();
        const stallLogs: string[] = [];
        const log = spyOn(logger, "log").mockImplementation((message) => {
            if (message.includes("retired without progress")) stallLogs.push(message);
        });
        useFakeProviders(() => {
            const minute = Math.floor((vt.now() - start) / 60_000);
            calls.set(minute, (calls.get(minute) ?? 0) + 1);
            throw new Error("provider unavailable");
        });
        probeRegister(db, project);
        const add = (ordinal: number) => {
            const commit = makeGitCommit(ordinal.toString(16).padStart(8, "0"), ordinal);
            upsertCommits(db, project, [commit]);
            saveCommitEmbedding(db, commit.sha, new Float32Array([1, 1]), primaryModelId(project));
            return commit.sha;
        };
        try {
            const kept = db
                .transaction(() => Array.from({ length: 900 }, (_, index) => add(index + 1)))
                .immediate();
            const full = [...kept, ...spillFiller.slice(kept.length)];
            const enqueue = (id: string) =>
                enqueueShadowEmbeddingItems(project, "commit", [...full, id]);
            enqueue(add(901));
            await flushShadowEmbeddingBacklog();
            for (let minute = 1; minute <= 12; minute++) {
                enqueue(add(901 + minute));
                await vt.advanceRetry();
                expect(calls.get(minute)).toBe(2);
            }
            expect(Math.max(...calls.values())).toBe(2);
            expect(stallLogs).toHaveLength(1);
            expect(stallLogs[0]).toContain(
                "the overflow scan will retry when the scope retry timer permits",
            );
        } finally {
            log.mockRestore();
            vt.restore();
        }
    });

    if (process.env.MC_MEASURE_SHADOW_SCAN === "1") {
        it("measures a full scope's candidate reads during live work", async () => {
            const db = useTempDb();
            const project = "git:closing-read-size";
            const blocker = "candidate read blocker";
            const held = Promise.withResolvers<void>();
            const release = Promise.withResolvers<void>();
            let liveCalls = 0;
            useFakeProviders(async (_config, texts) => {
                if (texts.includes(blocker)) {
                    held.resolve();
                    await release.promise;
                }
                if (texts[0]?.startsWith("measured kept")) return [];
                if (texts[0]?.startsWith("measured live")) liveCalls++;
                return texts.map(() => new Float32Array([1, 1]));
            });
            probeRegister(db, project);
            const rows = (prefix: string, count: number) =>
                db
                    .transaction(() =>
                        Array.from({ length: count }, (_, i) =>
                            probeAddMemory(db, project, `${prefix} ${i}`),
                        ),
                    )
                    .immediate();
            const kept = rows("measured kept", 4_096);
            const live = rows("measured live", 4_096);
            const spill = rows("measured spill", 64);
            const prepare = db.prepare.bind(db);
            const reads: Array<{ rows: number; elapsedMs: number }> = [];
            const stub = spyOn(db, "prepare").mockImplementation((sql) => {
                const statement = prepare(sql);
                if (!sql.includes("ORDER BY m.id LIMIT")) return statement;
                const all = statement.all.bind(statement);
                return Object.assign(Object.create(statement), {
                    all: (...args: Parameters<typeof all>) => {
                        const start = performance.now();
                        const rows = all(...args);
                        reads.push({ rows: rows.length, elapsedMs: performance.now() - start });
                        return rows;
                    },
                });
            });
            try {
                enqueueShadowEmbeddingItems(project, "memory", [
                    probeAddMemory(db, project, blocker),
                ]);
                await held.promise;
                for (let i = 0; i < live.length; i += 64) {
                    enqueueShadowEmbeddingItems(project, "memory", live.slice(i, i + 64));
                }
                enqueueShadowEmbeddingItems(project, "memory", [...kept, ...spill]);
                release.resolve();
                await flushShadowEmbeddingBacklog();
                expect(liveCalls).toBe(64);
                expect(Math.max(...reads.map((read) => read.rows))).toBe(8_256);
                console.info(`shadow scan measurement: ${JSON.stringify({ reads, liveCalls })}`);
            } finally {
                release.resolve();
                stub.mockRestore();
            }
        });
    }

    async function expectExcludedLiveRecovery(mode: "throw" | "partial") {
        const db = useTempDb();
        const project = "git:excluded-live-recovery";
        const target = "excluded live target";
        const held = Promise.withResolvers<void>();
        const release = Promise.withResolvers<void>();
        let now = 100_000;
        let faulted = false;
        let scanDuringLive: string | undefined;
        _setShadowBackfillNowForTests(() => now);
        useFakeProviders(async (_config, texts) => {
            if (texts.includes("excluded blocker")) {
                held.resolve();
                await release.promise;
            }
            if (texts.includes(target) && !faulted) {
                faulted = true;
                scanDuringLive = getShadowBackfillStopReason(project, "memory");
                if (mode === "throw") throw new Error("live provider failure");
                return texts.map((text) => (text === target ? null : new Float32Array([1, 1])));
            }
            return texts.map(() => new Float32Array([1, 1]));
        });
        probeRegister(db, project);
        const blocker = probeAddMemory(db, project, "excluded blocker");
        const anchor = probeAddMemory(db, project, "excluded deferred anchor");
        const spare = probeAddMemory(db, project, "excluded deferred spare");
        const id = probeAddMemory(db, project, target);
        const neighbor = probeAddMemory(db, project, "excluded live neighbor");
        const schedule = spyOn(globalThis, "setTimeout");
        try {
            enqueueShadowEmbeddingItems(project, "memory", [blocker]);
            await held.promise;
            enqueueShadowEmbeddingItems(project, "memory", [id, neighbor]);
            enqueueShadowEmbeddingItems(project, "memory", [
                anchor,
                spare,
                ...spillFiller.slice(2),
                id,
            ]);
            release.resolve();
            await flushShadowEmbeddingBacklog();
            expect(faulted).toBe(true);
            const vectors = loadAllEmbeddings(db, project, shadowModelId(project));
            expect(vectors.has(Number(id))).toBe(false);
            expect(vectors.has(Number(neighbor))).toBe(mode === "partial");
            expect(getShadowBackfillStopReason(project, "memory")).not.toBe("drained");
            expect(_getShadowOverflowOwnersForTests(project, "memory").heldIds.has(id)).toBe(true);
            const fired = new Set<number>();
            for (let attempt = 0; attempt < 4; attempt++) {
                const timer = schedule.mock.calls.findIndex(
                    ([callback], index) => isShadowRetryTimer(callback) && !fired.has(index),
                );
                if (timer < 0) break;
                fired.add(timer);
                now += Number(schedule.mock.calls[timer][1]);
                clearTimeout(schedule.mock.results[timer].value);
                Reflect.apply(schedule.mock.calls[timer][0], undefined, []);
                await flushShadowEmbeddingBacklog();
            }
            expect(loadAllEmbeddings(db, project, shadowModelId(project)).has(Number(id))).toBe(
                true,
            );
            expect(scanDuringLive).not.toBe("drained");
        } finally {
            release.resolve();
            schedule.mockRestore();
        }
    }

    it("keeps an excluded live ID recoverable after a provider throw", async () => {
        await expectExcludedLiveRecovery("throw");
    });

    it("keeps an excluded live ID recoverable after a partial reply", async () => {
        await expectExcludedLiveRecovery("partial");
    });

    it("keeps deferred-only missing rows pending until the retry writes them", async () => {
        const db = useTempDb();
        const project = "git:deferred-only";
        let now = 100_000;
        let calls = 0;
        _setShadowBackfillNowForTests(() => now);
        useFakeProviders((_config, texts) =>
            ++calls === 1 ? [] : texts.map(() => new Float32Array([1, 1])),
        );
        probeRegister(db, project);
        const id = probeAddMemory(db, project, "deferred-only row");
        const model = shadowModelId(project);
        const read = db.prepare(
            "SELECT provenance_json AS provenance FROM shadow_embedding_registrations WHERE project_path = ? AND scope = 'memory' AND model_id = ?",
        );
        const persistedReason = () => {
            const row = read.get(project, model) as { provenance: string };
            return parsePersistedShadowBackfillState(row.provenance)?.stopReason;
        };
        const schedule = spyOn(globalThis, "setTimeout");
        try {
            enqueueShadowEmbeddingItems(project, "memory", [
                id,
                ...spillFiller.slice(1),
                "9999999",
            ]);
            let passes = 0;
            await flushShadowEmbeddingBacklog(project, () => {
                expect(++passes).toBeLessThan(5);
            });
            expect(getShadowBackfillStopReason(project, "memory")).not.toBe("drained");
            expect(persistedReason()).not.toBe("drained");
            expect(schedule.mock.calls.filter(([, delay]) => delay === 0)).toHaveLength(1);
            expect(loadAllEmbeddings(db, project, model).has(Number(id))).toBe(false);
            const timer = schedule.mock.calls.findIndex(
                ([callback, delay]) => isShadowRetryTimer(callback) && delay === 3_600_000,
            );
            expect(timer).toBeGreaterThanOrEqual(0);
            now += 3_600_000;
            clearTimeout(schedule.mock.results[timer].value);
            Reflect.apply(schedule.mock.calls[timer][0], undefined, []);
            await flushShadowEmbeddingBacklog();
            expect(calls).toBe(2);
            expect(loadAllEmbeddings(db, project, model).has(Number(id))).toBe(true);
            expect(getShadowBackfillStopReason(project, "memory")).toBe("drained");
            expect(persistedReason()).toBe("drained");
        } finally {
            schedule.mockRestore();
        }
    });

    it("leaves historical spill rows for a trusted registration under the untrusted latch", async () => {
        const db = useTempDb();
        const project = "git:untrusted-spill-scan";
        useFakeProviders();
        probeRegister(db, project);
        seedPrimaryMemories(db, project, 10);
        const refused = probeAddMemory(db, project, "refused beyond deferred cap");
        markProjectLoadUntrusted(project);
        const prepare = spyOn(db, "prepare");
        try {
            enqueueShadowEmbeddingItems(project, "memory", [...spillFiller, refused]);
            await flushShadowEmbeddingBacklog();
            expect(countShadowMemoryRows(db, project, shadowModelId(project))).toBe(0);
            expect(
                prepare.mock.calls.some(([sql]) =>
                    sql.includes("UPDATE shadow_embedding_registrations"),
                ),
            ).toBe(false);
        } finally {
            prepare.mockRestore();
        }
        probeRegister(db, project);
        await flushShadowEmbeddingBacklog();
        expect(countShadowMemoryRows(db, project, shadowModelId(project))).toBe(11);
    });

    it("parks an active overflow scan until a trusted registration", async () => {
        const db = useTempDb();
        const project = "git:untrusted-active-spill-scan";
        const entered = Promise.withResolvers<void>();
        const release = Promise.withResolvers<void>();
        const sent: string[] = [];
        useFakeProviders(async (_config, texts) => {
            sent.push(...texts);
            if (texts.includes("first historical row")) {
                entered.resolve();
                await release.promise;
            }
            return texts.map(() => new Float32Array([1, 1]));
        });
        probeRegister(db, project);
        const first = probeAddMemory(db, project, "first historical row");
        try {
            enqueueShadowEmbeddingItems(project, "memory", [...spillFiller, first]);
            await entered.promise;
            markProjectLoadUntrusted(project);
            const next = probeAddMemory(db, project, "next historical row");
            release.resolve();
            await flushShadowEmbeddingBacklog();
            expect(sent).toEqual(["first historical row"]);
            expect(loadAllEmbeddings(db, project, shadowModelId(project)).has(Number(next))).toBe(
                false,
            );
            probeRegister(db, project);
            await flushShadowEmbeddingBacklog();
            expect(sent).toEqual(["first historical row", "next historical row"]);
            expect(loadAllEmbeddings(db, project, shadowModelId(project)).has(Number(next))).toBe(
                true,
            );
        } finally {
            release.resolve();
        }
    });

    for (const failure of ["throw", "empty reply"] as const) {
        it(`B: overflow scan after one ${failure} with busy producers, restart=true`, async () => {
            const db = useTempDb();
            const project = "git:overflow-restart";
            const vt = useReviewClock();
            let failed = false;
            useFakeProviders((_config, texts) => {
                if (texts.includes("never queued target") && !failed) {
                    failed = true;
                    probeAddMemory(db, project, "produced during the failed scan");
                    if (failure === "throw") throw new Error("transient provider failure");
                    return [];
                }
                return texts.map(() => new Float32Array([1, 1]));
            });
            probeRegister(db, project);
            const target = probeAddMemory(db, project, "never queued target");
            const refused = probeAddMemory(db, project, "refused beyond deferred cap");
            try {
                enqueueShadowEmbeddingItems(project, "memory", [...spillFiller, refused]);
                await flushShadowEmbeddingBacklog();
                expect(failed).toBe(true);
                expect(getShadowBackfillStopReason(project, "memory")).toBe("stalled_no_progress");
                unregisterProjectShadowEmbedding(project);
                probeRegister(db, project);
                await flushShadowEmbeddingBacklog();
                expect({
                    stop: getShadowBackfillStopReason(project, "memory"),
                    targetEmbedded: loadAllEmbeddings(db, project, shadowModelId(project)).has(
                        Number(target),
                    ),
                }).toEqual({ stop: "drained", targetEmbedded: true });
            } finally {
                vt.restore();
            }
        });
    }

    for (const manualBackfill of [true, false]) {
        for (const changed of [true, false]) {
            it(`${manualBackfill ? "manual" : "registration"} backfill ${changed ? "continues on changed candidates" : "stalls on unchanged candidates"} after an empty reply`, async () => {
                const db = useTempDb();
                const project = "git:ordinary-empty-reply";
                let calls = 0;
                let first: string;
                useFakeProviders((_config, texts) => {
                    if (++calls === 1) {
                        if (changed) {
                            saveEmbedding(
                                db,
                                Number(first),
                                new Float32Array([1, 1]),
                                shadowModelId(project),
                            );
                        }
                        return [];
                    }
                    return texts.map(() => new Float32Array([1, 1]));
                });
                probeRegister(db, project);
                first = probeAddMemory(db, project, "ordinary first candidate");
                const second = probeAddMemory(db, project, "ordinary second candidate");
                registerProjectShadowEmbedding(
                    db,
                    project,
                    synapseConfig("fp-review"),
                    "/tmp/review-shadow",
                    { manualBackfill },
                );
                const log = spyOn(logger, "log");
                try {
                    await flushShadowEmbeddingBacklog();
                    if (!changed) {
                        probeRegister(db, project);
                        await flushShadowEmbeddingBacklog();
                        const stalls = log.mock.calls.filter(([message]) =>
                            message.includes("retired without progress"),
                        );
                        expect(stalls).toHaveLength(1);
                        expect(stalls[0][0]).toContain(
                            "automatic registration will not retry unchanged candidates",
                        );
                    }
                } finally {
                    log.mockRestore();
                }
                expect(
                    loadAllEmbeddings(db, project, shadowModelId(project)).has(Number(second)),
                ).toBe(changed);
                expect(calls).toBe(changed ? 2 : 1);
                expect(getShadowBackfillStopReason(project, "memory")).toBe(
                    changed ? "drained" : "stalled_no_progress",
                );
            });
        }
    }

    it("keeps overflow recoverable across seeded shadow worker schedules", async () => {
        const db = useTempDb();
        const seeds = process.env.MC_FULL_SHADOW_SCHEDULES === "1" ? 500 : 30;
        const startedAt = performance.now();
        const vector = new Float32Array([1, 1]);
        const schedule = spyOn(globalThis, "setTimeout");
        let timerCursor = 0;
        let now = 100_000;
        _setShadowBackfillNowForTests(() => now);
        try {
            for (let seed = 1; seed <= seeds; seed++) {
                let state = seed;
                const pick = (bound: number) => {
                    state ^= state << 13;
                    state ^= state >>> 17;
                    state ^= state << 5;
                    return (state >>> 0) % bound;
                };
                const scope = (["memory", "commit", "chunk"] as const)[(seed - 1) % 3];
                const full = seed % 2 === 1;
                const project = `git:shadow-schedule-${seed}`;
                const trace: string[] = [`${scope} deferred=${full ? "full" : "has room"}`];
                const held = Promise.withResolvers<void>();
                const release = Promise.withResolvers<void>();
                const overflowed: string[] = [];
                const blockerText = "schedule blocker";
                let healthy = false;
                let firstLive = true;
                let liveRefusedTarget = false;
                let drainedDuringLive = false;
                let ordinal = 0;
                useFakeProviders(async (_config, texts) => {
                    if (texts.includes(blockerText)) {
                        held.resolve();
                        await release.promise;
                        return texts.map(() => vector);
                    }
                    const contains = (tag: string) => texts.some((text) => text.includes(tag));
                    const anchors = contains("deferred anchor");
                    const isTarget = contains("spill target");
                    let outcome = "success";
                    if (!healthy) {
                        if (anchors && full) outcome = "empty";
                        else if (isTarget && firstLive) {
                            firstLive = false;
                            drainedDuringLive =
                                getShadowBackfillStopReason(project, scope) === "drained";
                            const outcomes = ["throw", "partial", "empty", "success"];
                            outcome =
                                seed === 1 || seed === 4
                                    ? "throw"
                                    : seed === 2
                                      ? "partial"
                                      : outcomes[pick(outcomes.length)];
                            liveRefusedTarget = outcome !== "success";
                        } else if (!anchors) outcome = ["success", "empty", "partial"][pick(3)];
                    }
                    trace.push(`provider ${texts.length}${anchors ? " anchors" : ""}: ${outcome}`);
                    if (outcome === "throw") throw new Error("seeded provider failure");
                    if (outcome === "empty") return [];
                    return texts.map((text) =>
                        outcome === "partial" && text.includes("spill target") ? null : vector,
                    );
                });
                registerProjectEmbedding(
                    db,
                    project,
                    localConfig("model-primary"),
                    { memoryEnabled: true, gitCommitEnabled: true },
                    "/tmp/shadow-schedule",
                );
                registerProjectShadowEmbedding(
                    db,
                    project,
                    synapseConfig("fp-schedule"),
                    "/tmp/shadow-schedule",
                );
                const tables = {
                    memory: ["memory_embeddings", "memory_id"],
                    commit: ["git_commit_embeddings", "sha"],
                    chunk: ["compartment_chunk_embeddings", "compartment_id"],
                };
                const [table, key] = tables[scope];
                const read = db.prepare(
                    `SELECT 1 FROM ${table} WHERE ${key} = ? AND model_id = ? LIMIT 1`,
                );
                const model =
                    scope === "chunk" ? shadowChunkModelId(project) : shadowModelId(project);
                const checkpoint = (requireVectors = false) => {
                    const { heldIds, scanWillRetry } = _getShadowOverflowOwnersForTests(
                        project,
                        scope,
                    );
                    const missing = overflowed.filter(
                        (id) =>
                            !read.get(id, model) &&
                            (requireVectors || (!heldIds.has(id) && !scanWillRetry)),
                    );
                    if (missing.length > 0)
                        throw new Error(`lost overflow IDs: ${missing.join(", ")}`);
                };
                const add = (text: string) => {
                    ordinal++;
                    if (scope === "memory") return probeAddMemory(db, project, text);
                    if (scope === "commit") {
                        const commit = makeGitCommit(
                            (seed * 100 + ordinal).toString(16).padStart(8, "0"),
                            ordinal,
                        );
                        upsertCommits(db, project, [{ ...commit, message: text }]);
                        saveCommitEmbedding(db, commit.sha, vector, primaryModelId(project));
                        return commit.sha;
                    }
                    const session = `schedule-${seed}-${ordinal}`;
                    recordSessionProjectIdentity(db, session, project);
                    const result = db
                        .prepare(
                            "INSERT INTO message_history_fts (session_id, message_ordinal, message_id, role, content) VALUES (?, 1, 'a1', 'assistant', ?)",
                        )
                        .run(session, text) as { lastInsertRowid: number | bigint };
                    recordMessageFtsRowid(db, session, 1, result.lastInsertRowid);
                    appendCompartments(db, session, [
                        {
                            sequence: 0,
                            startMessage: 1,
                            endMessage: 1,
                            startMessageId: "a1",
                            endMessageId: "a1",
                            title: text,
                            content: text,
                            p1: text,
                        },
                    ]);
                    const [{ id }] = getCompartments(db, session);
                    const canonical = buildCanonicalChunkTextFromFts(db, session, 1, 1) ?? "";
                    replaceCompartmentChunkEmbeddings(
                        db,
                        chunkCanonicalText(canonical, 1, 1, 8192).map((window) => ({
                            compartmentId: id,
                            sessionId: session,
                            projectPath: project,
                            window,
                            modelId: primaryChunkModelId(project),
                            vector,
                        })),
                    );
                    return String(id);
                };
                const flush = async () => {
                    await flushShadowEmbeddingBacklog(undefined, () => {
                        trace.push("worker pass");
                    });
                    checkpoint();
                };
                const fireRetry = async () => {
                    while (timerCursor < schedule.mock.calls.length) {
                        const index = timerCursor++;
                        const [callback, delay] = schedule.mock.calls[index];
                        if (!isShadowRetryTimer(callback)) continue;
                        now += Number(delay);
                        trace.push(`clock +${delay}; fire retry`);
                        clearTimeout(schedule.mock.results[index].value);
                        Reflect.apply(callback, undefined, []);
                        await flush();
                        return true;
                    }
                    return false;
                };
                try {
                    enqueueShadowEmbeddingItems(project, "memory", [
                        probeAddMemory(db, project, blockerText),
                    ]);
                    await held.promise;
                    const anchors = [add("deferred anchor a"), add("deferred anchor b")];
                    const target = add("spill target");
                    const neighbor = add("live neighbor");
                    const live = pick(2) === 0 ? [target, neighbor] : [neighbor, target];
                    const spills =
                        seed > 2 && seed !== 4 && pick(3) === 0
                            ? [add("spill without live owner")]
                            : [];
                    overflowed.push(...anchors, target, ...spills);
                    const filler = spillFiller.slice(anchors.length);
                    const enqueueLive = () => {
                        trace.push(`enqueue live ${live.join(",")}`);
                        enqueueShadowEmbeddingItems(project, scope, live);
                    };
                    const enqueueOverflow = () => {
                        trace.push(`enqueue ${filler.length + overflowed.length} overflow IDs`);
                        enqueueShadowEmbeddingItems(project, scope, [
                            ...anchors,
                            ...filler,
                            target,
                            ...spills,
                        ]);
                    };
                    if (pick(2) === 0) {
                        enqueueLive();
                        enqueueOverflow();
                    } else {
                        enqueueOverflow();
                        enqueueLive();
                    }
                    const fills = seed > 2 && pick(5) === 0 ? 63 : pick(4);
                    for (let turn = 0; turn < fills; turn++) {
                        enqueueShadowEmbeddingItems(project, scope, [spillFiller[turn]]);
                    }
                    trace.push(`enqueue ${fills} waiting entries; release blocker; flush`);
                    checkpoint();
                    release.resolve();
                    await flush();
                    if (drainedDuringLive)
                        throw new Error("the scan retired while live still owned a spill ID");
                    if (
                        !full &&
                        liveRefusedTarget &&
                        !_getShadowOverflowOwnersForTests(project, scope).heldIds.has(target)
                    ) {
                        throw new Error(
                            `the deferred lane did not recover refused live ID ${target}`,
                        );
                    }
                    if (seed > 2 && pick(2) === 0) {
                        trace.push("try same live request inside duplicate budget; flush");
                        enqueueLive();
                        await flush();
                    }
                    if (seed > 2 && pick(3) === 0) await fireRetry();
                    healthy = true;
                    trace.push("provider healthy; exhaust retry timers");
                    let retries = 0;
                    while (await fireRetry()) {
                        if (++retries > 24) throw new Error("retry loop did not settle");
                    }
                    checkpoint(true);
                } catch (error) {
                    throw new Error(
                        `seed ${seed} (run seeds 1..${seed} to reproduce with the shared database and clock): ${trace.join(" → ")}`,
                        { cause: error },
                    );
                } finally {
                    release.resolve();
                    unregisterProjectShadowEmbedding(project);
                    await unregisterProjectEmbedding(project);
                }
            }
            console.info(
                `shadow overflow invariant: ${seeds} seeds in ${Math.round(performance.now() - startedAt)} ms`,
            );
        } finally {
            schedule.mockRestore();
        }
    }, 120_000);

    it("gives the 65th deferred ID a turn on the second attempt", async () => {
        const db = useTempDb();
        const project = "git:deferred-id-rotation";
        const target = "recoverable deferred memory";
        const attempts: string[][] = [];
        let now = 100_000;
        _setShadowBackfillNowForTests(() => now);
        useFakeProviders((_config, texts) => {
            attempts.push([...texts]);
            return texts.map((text) => (text === target ? new Float32Array([1, 1]) : null));
        });
        probeRegister(db, project);
        const ids = Array.from({ length: 64 }, (_, index) =>
            probeAddMemory(db, project, `unembeddable deferred memory ${index}`),
        );
        const targetId = Number(probeAddMemory(db, project, target));
        const schedule = spyOn(globalThis, "setTimeout");
        try {
            enqueueShadowEmbeddingItems(project, "memory", [...ids, String(targetId)]);
            await flushShadowEmbeddingBacklog();
            expect(attempts).toHaveLength(1);
            expect(attempts[0]).toHaveLength(64);
            expect(attempts[0]).not.toContain(target);
            const timer = schedule.mock.calls.findIndex(
                ([callback, delay]) => isShadowRetryTimer(callback) && delay === 3_600_000,
            );
            expect(timer).toBeGreaterThanOrEqual(0);
            clearTimeout(schedule.mock.results[timer].value);
            now += 3_600_000;
            Reflect.apply(schedule.mock.calls[timer][0], undefined, []);
            await flushShadowEmbeddingBacklog();
            expect(attempts).toHaveLength(2);
            expect(attempts[1]).toContain(target);
            const vectors = loadAllEmbeddings(db, project, shadowModelId(project));
            expect([...vectors.keys()]).toEqual([targetId]);
        } finally {
            schedule.mockRestore();
        }
    });

    it("rate limits identical deferred requests on a fixed clock", async () => {
        await expectDeferredRetryBound(false);
    });

    it("rate limits changing deferred requests on a fixed clock", async () => {
        await expectDeferredRetryBound(true);
    });

    async function withDeferredRetryTimer(
        check: (retry: {
            fire: (delay: number) => void;
            setNow: (value: number) => void;
            nextDelay: () => number;
            expectRecovered: () => Promise<void>;
            flushWithWake: () => Promise<number>;
        }) => Promise<void>,
    ): Promise<void> {
        const db = useTempDb();
        const project = "git:overflow-flush-tick";
        let now = 100_000;
        let shadowCalls = 0;
        _setShadowBackfillNowForTests(() => now);
        useFakeProviders((_config, texts) => {
            shadowCalls += 1;
            return texts.map(() => (shadowCalls === 1 ? null : new Float32Array([1, 1])));
        });
        probeRegister(db, project);
        const id = probeAddMemory(db, project, "flush tick row");
        const schedule = spyOn(globalThis, "setTimeout");
        const fire = (delay: number) => {
            const index = schedule.mock.calls.findLastIndex(
                ([callback, ms]) => isShadowRetryTimer(callback) && ms === delay,
            );
            expect(index).toBeGreaterThanOrEqual(0);
            clearTimeout(schedule.mock.results[index].value);
            Reflect.apply(schedule.mock.calls[index][0], undefined, []);
        };
        try {
            enqueueShadowEmbeddingItems(project, "memory", Array(65).fill(id));
            await flushShadowEmbeddingBacklog();
            await check({
                fire,
                setNow: (value) => {
                    now = value;
                },
                nextDelay: () => {
                    const latest = schedule.mock.calls.findLast(([callback]) =>
                        isShadowRetryTimer(callback),
                    );
                    return Number(latest?.[1]);
                },
                expectRecovered: async () => {
                    await flushShadowEmbeddingBacklog();
                    expect(shadowCalls).toBe(2);
                    const vectors = loadAllEmbeddings(db, project, shadowModelId(project));
                    expect(vectors.has(Number(id))).toBe(true);
                },
                flushWithWake: async () => {
                    enqueueShadowEmbeddingItems(project, "memory", ["999999"]);
                    let passes = 0;
                    await flushShadowEmbeddingBacklog(project, () => {
                        passes += 1;
                        if (passes === 1) fire(3_600_000);
                    });
                    return passes;
                },
            });
        } finally {
            schedule.mockRestore();
        }
    }

    it("backs off when the retry timer wakes with an unchanged clock", async () => {
        await withDeferredRetryTimer(async ({ fire, nextDelay }) => {
            fire(3_600_000);
            expect(nextDelay()).toBe(60_000);
        });
    });

    it("backs off when the retry timer wakes after the clock steps back", async () => {
        await withDeferredRetryTimer(async ({ fire, setNow, nextDelay, expectRecovered }) => {
            setNow(-500_000);
            fire(3_600_000);
            expect(nextDelay()).toBe(60_000);
            setNow(3_700_000);
            fire(60_000);
            await expectRecovered();
        });
    });

    it("waits one second when the retry timer wakes just before its deadline", async () => {
        await withDeferredRetryTimer(async ({ fire, setNow, nextDelay }) => {
            setNow(3_699_999);
            fire(3_600_000);
            expect(nextDelay()).toBe(1_000);
        });
    });

    it("defers the retry when the retry timer wakes during an active flush", async () => {
        await withDeferredRetryTimer(async ({ setNow, flushWithWake, expectRecovered }) => {
            setNow(3_700_000);
            expect(await flushWithWake()).toBe(1);
            await expectRecovered();
        });
    });

    it("stalls a failed overflow scan even when its cohort changes during the call", async () => {
        const db = useTempDb();
        const project = "git:shadow-overflow-cohort-change";
        let shadowCalls = 0;
        useFakeProviders((_config, texts) => {
            shadowCalls += 1;
            if (shadowCalls === 1) {
                const memory = insertMemory(db, {
                    projectPath: project,
                    category: "CONSTRAINTS",
                    content: "new row during failed historical submission",
                });
                saveEmbedding(db, memory.id, new Float32Array([1, 1]), primaryModelId(project));
            }
            return texts.map(() => null);
        });
        registerProjectEmbedding(
            db,
            project,
            localConfig("model-primary"),
            { memoryEnabled: true, gitCommitEnabled: false },
            "/tmp/shadow-overflow-cohort-change",
        );
        registerProjectShadowEmbedding(
            db,
            project,
            synapseConfig("fp-cohort-change"),
            "/tmp/shadow-overflow-cohort-change",
        );
        const first = probeAddMemory(db, project, "first overflow cohort row");
        enqueueShadowEmbeddingItems(project, "memory", [...spillFiller, first]);
        await flushShadowEmbeddingBacklog();
        expect(shadowCalls).toBe(1);
        expect(getShadowBackfillStopReason(project, "memory")).toBe("stalled_no_progress");
        expect(getShadowBackfillRemaining(db, project).memory).toBe(2);
    });

    it("takes a first item over the byte budget and recovers all IDs of a batch over the row limit", async () => {
        useFakeProviders();
        const db = useTempDb();
        const project = "git:shadow-oversized-head";
        registerProjectEmbedding(
            db,
            project,
            localConfig("model-primary"),
            { memoryEnabled: true, gitCommitEnabled: false },
            "/tmp/shadow-oversized-head",
        );
        registerProjectShadowEmbedding(
            db,
            project,
            synapseConfig("fp-oversized-head"),
            "/tmp/shadow-oversized-head",
        );

        seedPrimaryMemories(db, project, 66);
        const ids = Array.from(
            loadAllEmbeddings(db, project, primaryModelId(project)).keys(),
            String,
        );
        const [first, ...rest] = ids;
        enqueueShadowEmbeddingItems(project, "memory", [first.padStart(512 * 1024 + 1, "0")]);
        await flushShadowEmbeddingBacklog(project);
        expect(countShadowMemoryRows(db, project, shadowModelId(project))).toBe(1);

        enqueueShadowEmbeddingItems(project, "memory", rest);
        await flushShadowEmbeddingBacklog(project);
        expect(countShadowMemoryRows(db, project, shadowModelId(project))).toBe(66);
    });

    async function expectProducerOverflowRecovered(scope: "commit" | "chunk"): Promise<void> {
        const db = useTempDb();
        const project = `git:shadow-overflow-${scope}`;
        const started = Promise.withResolvers<void>();
        const release = Promise.withResolvers<void>();
        const shadowBatches: string[][] = [];
        useFakeProviders(async (config, texts) => {
            if (config.provider === "synapse") {
                shadowBatches.push(texts);
                started.resolve();
                await release.promise;
            }
            return texts.map(() => new Float32Array([1, 1]));
        });
        registerProjectEmbedding(
            db,
            project,
            localConfig("model-primary", 512),
            { memoryEnabled: true, gitCommitEnabled: scope === "commit" },
            "/tmp/shadow-producer-overflow",
        );
        registerProjectShadowEmbedding(
            db,
            project,
            synapseConfig("fp-producer-overflow"),
            "/tmp/shadow-producer-overflow",
        );

        const rowCount = 67;
        const messageFor = (ordinal: number) => `overflow source row ${ordinal}`;
        const sourceIds = new Map<number, string | number>();
        const clock = spyOn(Date, "now").mockReturnValue(100_000);
        try {
            if (scope === "commit") {
                for (let ordinal = 1; ordinal <= rowCount; ordinal++) {
                    const commit = makeGitCommit(ordinal.toString(16).padStart(2, "0"), ordinal);
                    upsertCommits(db, project, [{ ...commit, message: messageFor(ordinal) }]);
                    sourceIds.set(ordinal, commit.sha);
                    const count = await drainCommitBacklogForProject(db, project, 110_000);
                    expect(count).toBe(1);
                    if (ordinal === 1) await started.promise;
                }
                expect(countEmbeddedCommits(db, project, primaryModelId(project))).toBe(rowCount);
            } else {
                const session = "ses-shadow-chunk-producer-overflow";
                recordSessionProjectIdentity(db, session, project);
                const insert = db.prepare(
                    "INSERT INTO message_history_fts (session_id, message_ordinal, message_id, role, content) VALUES (?, ?, ?, 'assistant', ?)",
                );
                appendCompartments(
                    db,
                    session,
                    Array.from({ length: rowCount }, (_, index) => {
                        const ordinal = index + 1;
                        const messageId = `a${ordinal}`;
                        const message = messageFor(ordinal);
                        const result = insert.run(session, ordinal, messageId, message) as {
                            lastInsertRowid: number | bigint;
                        };
                        recordMessageFtsRowid(db, session, ordinal, result.lastInsertRowid);
                        return {
                            sequence: index,
                            startMessage: ordinal,
                            endMessage: ordinal,
                            startMessageId: messageId,
                            endMessageId: messageId,
                            title: message,
                            content: message,
                            p1: message,
                        };
                    }),
                );
                for (const compartment of getCompartments(db, session)) {
                    sourceIds.set(compartment.startMessage, compartment.id);
                }
                let embedded = 0;
                while (embedded < rowCount) {
                    const count = await embedUnembeddedCompartmentChunksForProject(db, project);
                    expect(count).toBeGreaterThan(0);
                    if (embedded === 0) await started.promise;
                    embedded += count;
                }
                expect(embedded).toBe(rowCount);
            }
            expect(shadowBatches).toHaveLength(1);
            expect(getShadowBackfillRemaining(db, project)[scope]).toBe(rowCount);
        } finally {
            release.resolve();
            await flushShadowEmbeddingBacklog();
            clock.mockRestore();
        }

        const ordinals = (texts: string[]) =>
            texts.map((text) => Number(text.match(/overflow source row (\d+)/)?.[1]));
        const liveRows = new Set(
            ordinals(shadowBatches.filter((batch) => batch.length === 1).flat()),
        );
        const deferredRows = Array.from({ length: rowCount }, (_, index) => index + 1).filter(
            (ordinal) => !liveRows.has(ordinal),
        );
        expect(liveRows.size).toBe(65);
        expect(deferredRows).toHaveLength(2);
        const readShadow = db.prepare(
            scope === "commit"
                ? "SELECT 1 AS present FROM git_commit_embeddings WHERE sha = ? AND model_id = ?"
                : "SELECT 1 AS present FROM compartment_chunk_embeddings WHERE compartment_id = ? AND model_id = ? LIMIT 1",
        );
        const modelId = scope === "commit" ? shadowModelId(project) : shadowChunkModelId(project);
        for (const ordinal of deferredRows) {
            const id = sourceIds.get(ordinal);
            if (id === undefined) throw new Error(`No source ID for row ${ordinal}`);
            expect(readShadow.get(id, modelId)).toEqual({ present: 1 });
        }
        expect(shadowBatches.map((batch) => batch.length).sort()).toEqual([
            ...Array(65).fill(1),
            2,
        ]);
        const recoveredRows = new Set(
            ordinals(shadowBatches.find((batch) => batch.length === 2) ?? []),
        );
        expect(recoveredRows.size).toBe(2);
        expect(recoveredRows).toEqual(new Set(deferredRows));
        expect(getShadowBackfillRemaining(db, project)[scope]).toBe(0);
        if (scope === "commit") {
            expect(countEmbeddedCommits(db, project, shadowModelId(project))).toBe(rowCount);
        } else {
            const count = db
                .prepare(
                    "SELECT COUNT(DISTINCT compartment_id) AS count FROM compartment_chunk_embeddings WHERE project_path = ? AND model_id = ?",
                )
                .get(project, shadowChunkModelId(project));
            expect(count).toEqual({ count: rowCount });
        }
    }

    it("recovers commit producer overflow by deferred id", async () => {
        await expectProducerOverflowRecovered("commit");
    });

    it("recovers chunk producer overflow by deferred id", async () => {
        await expectProducerOverflowRecovered("chunk");
    });

    async function expectDelayedOverflow(
        action: "shadow" | "project" | "manual" | "provider" | false,
    ): Promise<void> {
        const db = useTempDb();
        const project = "git:shadow-overflow-wake";
        let now = 100_000;
        let shadowCalls = 0;
        _setShadowBackfillNowForTests(() => now);
        useFakeProviders((_config, texts) => {
            shadowCalls += 1;
            if (shadowCalls === 1) return texts.map(() => null);
            return texts.map(() => new Float32Array([1, 1]));
        });
        registerProjectEmbedding(
            db,
            project,
            localConfig("model-primary"),
            { memoryEnabled: true, gitCommitEnabled: false },
            "/tmp/shadow-overflow-wake",
        );
        registerProjectShadowEmbedding(
            db,
            project,
            synapseConfig("fp-wake"),
            "/tmp/shadow-overflow-wake",
        );
        seedPrimaryMemories(db, project, 2);
        const ids = [...loadAllEmbeddings(db, project, primaryModelId(project)).keys()].map(String);
        const overflow = Array.from({ length: 66 }, (_, index) => ids[index % ids.length]);
        const schedule = spyOn(globalThis, "setTimeout");
        const clear = spyOn(globalThis, "clearTimeout");
        try {
            enqueueShadowEmbeddingItems(project, "memory", overflow);
            await flushShadowEmbeddingBacklog();
            enqueueShadowEmbeddingItems(project, "memory", overflow);
            await flushShadowEmbeddingBacklog();
            const retry = schedule.mock.calls.findIndex(
                ([callback, ms]) => isShadowRetryTimer(callback) && ms === 3_600_000,
            );
            expect(retry).toBeGreaterThanOrEqual(0);
            expect(
                schedule.mock.calls.filter(([callback]) => isShadowRetryTimer(callback)),
            ).toHaveLength(1);
            const timer = schedule.mock.results[retry].value;
            expect(shadowCalls).toBe(1);
            now += 3_600_000;
            if (action) {
                if (action === "shadow") unregisterProjectShadowEmbedding(project);
                else if (action === "project") await unregisterProjectEmbedding(project);
                else {
                    registerProjectShadowEmbedding(
                        db,
                        project,
                        synapseConfig(action === "manual" ? "fp-wake" : "fp-wake-rotated"),
                        "/tmp/shadow-overflow-wake",
                        { manualBackfill: action === "manual" },
                    );
                }
                expect(clear).toHaveBeenCalledWith(timer);
                if (action === "manual" || action === "provider") {
                    await flushShadowEmbeddingBacklog();
                    expect(shadowCalls).toBe(2);
                    expect(countShadowMemoryRows(db, project, shadowModelId(project))).toBe(2);
                }
                return;
            }
            clearTimeout(timer);
            Reflect.apply(schedule.mock.calls[retry][0], undefined, []);
            await flushShadowEmbeddingBacklog();
            expect(shadowCalls).toBe(2);
            const primary = loadAllEmbeddings(db, project, primaryModelId(project));
            const shadow = loadAllEmbeddings(db, project, shadowModelId(project));
            expect(new Set(shadow.keys())).toEqual(new Set(primary.keys()));
            expect(shadow.size).toBe(2);
        } finally {
            schedule.mockRestore();
            clear.mockRestore();
        }
    }

    it("retries stalled overflow after the delay without another enqueue", async () => {
        await expectDelayedOverflow(false);
    });

    it("clears the delayed overflow timer when the shadow lane is disposed", async () => {
        await expectDelayedOverflow("shadow");
    });

    it("clears the delayed overflow timer when the project is unregistered", async () => {
        await expectDelayedOverflow("project");
    });

    it("clears the delayed overflow timer on manual backfill", async () => {
        await expectDelayedOverflow("manual");
    });

    it("clears the delayed overflow timer on shadow provider change", async () => {
        await expectDelayedOverflow("provider");
    });

    function probeAddMemory(db: ReturnType<typeof openDatabase>, project: string, text: string) {
        const memory = insertMemory(db, {
            projectPath: project,
            category: "CONSTRAINTS",
            content: text,
        });
        saveEmbedding(db, memory.id, new Float32Array([1, 1]), primaryModelId(project));
        return String(memory.id);
    }

    function probeRegister(
        db: ReturnType<typeof openDatabase>,
        project: string,
        memoryEnabled = true,
    ) {
        registerProjectEmbedding(
            db,
            project,
            localConfig("model-primary"),
            { memoryEnabled, gitCommitEnabled: false },
            "/tmp/review-shadow",
        );
        registerProjectShadowEmbedding(
            db,
            project,
            synapseConfig("fp-review"),
            "/tmp/review-shadow",
        );
    }

    it("review probe: settled overflow limits identical and changing retries on a fixed clock", async () => {
        const db = useTempDb();
        const target = "git:review-stall";
        const busy = "git:review-busy";
        const oldAndNew: string[][] = [];
        let hold: {
            started: ReturnType<typeof Promise.withResolvers<void>>;
            done: ReturnType<typeof Promise.withResolvers<void>>;
        };
        const now = 1_800_000_000_000;
        _setShadowBackfillNowForTests(() => now);
        useFakeProviders(async (config, texts) => {
            if (config.provider === "synapse" && texts[0]?.startsWith("blocker ")) {
                hold.started.resolve();
                await hold.done.promise;
            }
            if (texts.some((text) => text.startsWith("target "))) {
                oldAndNew.push([...texts].sort());
                return texts.map(() => null);
            }
            return texts.map(() => new Float32Array([1, 1]));
        });
        probeRegister(db, busy);
        probeRegister(db, target);
        probeAddMemory(db, target, "target old");
        registerProjectShadowEmbedding(
            db,
            target,
            synapseConfig("fp-review"),
            "/tmp/review-shadow",
        );
        await flushShadowEmbeddingBacklog();
        expect(getShadowBackfillStopReason(target, "memory")).toBe("stalled_no_progress");

        const filler = probeAddMemory(db, busy, "queue filler");
        let sameID = "";
        for (let i = 0; i < 3; i++) {
            hold = { started: Promise.withResolvers<void>(), done: Promise.withResolvers<void>() };
            const blocker = probeAddMemory(db, busy, `blocker ${i}`);
            enqueueShadowEmbeddingItems(busy, "memory", [blocker]);
            try {
                await hold.started.promise;
                for (let j = 0; j < 64; j++) enqueueShadowEmbeddingItems(busy, "memory", [filler]);
                if (i !== 1) sameID = probeAddMemory(db, target, `target new ${i}`);
                enqueueShadowEmbeddingItems(target, "memory", [sameID]);
            } finally {
                hold.done.resolve();
                await flushShadowEmbeddingBacklog();
            }
            expect(getShadowBackfillStopReason(target, "memory")).toBe("stalled_no_progress");
        }
        expect(oldAndNew).toEqual([["target old"], ["target new 0"]]);
    });

    it("review probe: a live write can duplicate an in-flight historical row in a different batch", async () => {
        const db = useTempDb();
        const project = "git:review-duplicate";
        const started = Promise.withResolvers<void>();
        const done = Promise.withResolvers<void>();
        const requests: string[][] = [];
        _setShadowBackfillNowForTests(() => 1_800_000_000_000);
        useFakeProviders(async (_config, texts) => {
            requests.push([...texts].sort());
            if (requests.length === 1) {
                started.resolve();
                await done.promise;
            }
            return texts.map(() => new Float32Array([1, 1]));
        });
        probeRegister(db, project);
        const a = probeAddMemory(db, project, "duplicate A");
        probeAddMemory(db, project, "historical B");
        registerProjectShadowEmbedding(
            db,
            project,
            synapseConfig("fp-review"),
            "/tmp/review-shadow",
        );
        try {
            // No flush or extra producer call was needed to start the idle worker.
            await started.promise;
            enqueueShadowEmbeddingItems(project, "memory", [a]);
        } finally {
            done.resolve();
            await flushShadowEmbeddingBacklog();
        }
        expect(requests).toEqual([["duplicate A", "historical B"], ["duplicate A"]]);
    });

    it("review probe: a stable nonempty live queue does not starve overflow", async () => {
        const db = useTempDb();
        const project = "git:review-starved";
        const busy = "git:review-steady";
        const started = Promise.withResolvers<void>();
        const done = Promise.withResolvers<void>();
        const filled = Promise.withResolvers<void>();
        const endArrivals = Promise.withResolvers<void>();
        let draining = false;
        let arrivals = 0;
        let recovered = 0;
        let arrivalsAtRecovery = Infinity;
        useFakeProviders(async (_config, texts) => {
            if (texts[0] === "first live") {
                started.resolve();
                await done.promise;
            }
            if (draining && texts[0]?.startsWith("live ") && arrivals < 130) {
                const id = probeAddMemory(db, busy, `live arrival ${++arrivals}`);
                enqueueShadowEmbeddingItems(busy, "memory", [id]);
                if (arrivals === 130) {
                    filled.resolve();
                    await endArrivals.promise;
                }
            }
            if (texts.includes("starved row")) {
                recovered++;
                arrivalsAtRecovery = arrivals;
            }
            return texts.map(() => new Float32Array([1, 1]));
        });
        probeRegister(db, project);
        probeRegister(db, busy);
        enqueueShadowEmbeddingItems(busy, "memory", [probeAddMemory(db, busy, "first live")]);
        try {
            await started.promise;
            for (let i = 0; i < 64; i++) {
                enqueueShadowEmbeddingItems(busy, "memory", [
                    probeAddMemory(db, busy, `live seed ${i}`),
                ]);
            }
            const id = probeAddMemory(db, project, "starved row");
            enqueueShadowEmbeddingItems(project, "memory", [id]);
            draining = true;
            done.resolve();
            await filled.promise;
            expect(arrivalsAtRecovery).toBeLessThanOrEqual(1);
            expect(recovered).toBe(1);
            expect(loadAllEmbeddings(db, project, shadowModelId(project)).has(Number(id))).toBe(
                true,
            );
        } finally {
            done.resolve();
            endArrivals.resolve();
            await flushShadowEmbeddingBacklog();
        }
        expect(recovered).toBe(1);
    });

    it("review probe: the first 64 failed candidates do not hide a refused row", async () => {
        const db = useTempDb();
        const project = "git:review-behind-stall";
        const busy = "git:review-block-behind-stall";
        const started = Promise.withResolvers<void>();
        const done = Promise.withResolvers<void>();
        let freshCalls = 0;
        let refusedId = "";
        _setShadowBackfillNowForTests(() => 1_800_000_000_000);
        useFakeProviders(async (_config, texts) => {
            if (texts[0] === "hold for stall") {
                started.resolve();
                await done.promise;
            }
            if (texts.includes("recoverable new row")) freshCalls++;
            return texts.map((text) => (text.startsWith("bad ") ? null : new Float32Array([1, 1])));
        });
        probeRegister(db, project);
        probeRegister(db, busy);
        for (let i = 0; i < 64; i++) probeAddMemory(db, project, `bad historical ${i}`);
        registerProjectShadowEmbedding(
            db,
            project,
            synapseConfig("fp-review"),
            "/tmp/review-shadow",
        );
        await flushShadowEmbeddingBacklog();
        expect(getShadowBackfillStopReason(project, "memory")).toBe("stalled_no_progress");
        enqueueShadowEmbeddingItems(busy, "memory", [probeAddMemory(db, busy, "hold for stall")]);
        try {
            await started.promise;
            const filler = probeAddMemory(db, busy, "filler for stall");
            for (let i = 0; i < 64; i++) enqueueShadowEmbeddingItems(busy, "memory", [filler]);
            refusedId = probeAddMemory(db, project, "recoverable new row");
            enqueueShadowEmbeddingItems(project, "memory", [refusedId]);
        } finally {
            done.resolve();
            await flushShadowEmbeddingBacklog();
        }
        expect(freshCalls).toBe(1);
        expect(loadAllEmbeddings(db, project, shadowModelId(project)).has(Number(refusedId))).toBe(
            true,
        );
        expect(getShadowBackfillRemaining(db, project).memory).toBe(64);
        expect(getShadowBackfillStopReason(project, "memory")).toBe("stalled_no_progress");
    });

    it("review probe: a failed overflow bookkeeping write cannot escape enqueue", async () => {
        const db = useTempDb();
        const project = "git:review-bookkeeping";
        useFakeProviders();
        probeRegister(db, project);
        const ids = Array.from({ length: 65 }, (_, i) =>
            probeAddMemory(db, project, `bookkeeping ${i}`),
        );
        db.exec(`CREATE TEMP TRIGGER review_refuse_shadow_state BEFORE UPDATE OF provenance_json
            ON shadow_embedding_registrations BEGIN SELECT RAISE(ABORT, 'review shadow state write'); END`);
        try {
            expect(() => enqueueShadowEmbeddingItems(project, "memory", ids)).not.toThrow();
            expect(loadAllEmbeddings(db, project, primaryModelId(project)).size).toBe(65);
            expect(getShadowBackfillRemaining(db, project).memory).toBe(65);
        } finally {
            db.exec("DROP TRIGGER review_refuse_shadow_state");
            await flushShadowEmbeddingBacklog();
        }
        expect(countShadowMemoryRows(db, project, shadowModelId(project))).toBe(65);
    });

    it("review probe: disabled shadow enqueue has no statements, timer, or write", async () => {
        const db = useTempDb();
        const project = "git:review-shadow-off";
        useFakeProviders();
        registerProjectEmbedding(
            db,
            project,
            localConfig("model-primary"),
            { memoryEnabled: true, gitCommitEnabled: false },
            "/tmp/review-shadow",
        );
        const ids = Array.from({ length: 65 }, (_, i) => probeAddMemory(db, project, `off ${i}`));
        const changes = db.prepare("SELECT total_changes() AS n");
        const baseline = changes.get();
        const prepare = spyOn(db, "prepare");
        const schedule = spyOn(globalThis, "setTimeout");
        try {
            enqueueShadowEmbeddingItems(project, "memory", ids);
            enqueueShadowEmbeddingItems(project, "commit", ["commit"]);
            enqueueShadowEmbeddingItems(project, "chunk", ["1"]);
            expect(prepare).not.toHaveBeenCalled();
            expect(schedule).not.toHaveBeenCalled();
            expect(changes.get()).toEqual(baseline);
        } finally {
            schedule.mockRestore();
            prepare.mockRestore();
        }
    });

    it("review probe: OpenCode does not activate a new shadow on an untrusted config", async () => {
        const { mkdirSync, writeFileSync } = await import("node:fs");
        const { resolveProjectIdentity } = await import("./memory/project-identity");
        const { ensureProjectRegisteredFromOpenCodeDirectory } = await import(
            "../../plugin/embedding-bootstrap"
        );
        const db = useTempDb();
        const dir = createTestTempDirFromPath(join(tmpdir(), "shadow-review-trust-"));
        tempDirs.push(dir);
        const oldConfig = process.env.XDG_CONFIG_HOME;
        const oldHome = process.env.HOME;
        process.env.XDG_CONFIG_HOME = join(dir, "config");
        process.env.HOME = join(dir, "home");
        const projectDir = join(dir, "project");
        mkdirSync(projectDir, { recursive: true });
        mkdirSync(join(dir, "config", "cortexkit"), { recursive: true });
        writeFileSync(
            join(dir, "config", "cortexkit", "magic-context.json"),
            JSON.stringify({
                embedding: { provider: "local", model: 123 },
                shadow_embedding: { enabled: true },
            }),
        );
        let synapseFactories = 0;
        _setTestProviderFactoryForProject((config) => {
            if (config.provider === "synapse") synapseFactories++;
            return new FakeEmbeddingProvider("fake");
        });
        try {
            const project = resolveProjectIdentity(projectDir);
            await ensureProjectRegisteredFromOpenCodeDirectory(projectDir, db);
            expect(getProjectEmbeddingSnapshot(project)?.runtimeFingerprint).toStartWith(
                "observation:",
            );
            expect(getShadowEmbeddingMeasurementCohort(project)).toBeNull();
            expect(synapseFactories).toBe(0);
        } finally {
            if (oldConfig === undefined) delete process.env.XDG_CONFIG_HOME;
            else process.env.XDG_CONFIG_HOME = oldConfig;
            if (oldHome === undefined) delete process.env.HOME;
            else process.env.HOME = oldHome;
        }
    });

    it("re-embeds the historical corpus under the new identity after a rotation, in bounded chunks", async () => {
        useFakeProviders();
        const db = useTempDb();
        const projectIdentity = "git:shadow-rotate";
        registerProjectEmbedding(
            db,
            projectIdentity,
            localConfig("model-primary"),
            { memoryEnabled: true, gitCommitEnabled: true },
            "/tmp/shadow-rotate",
        );
        // 150 > SHADOW_MAX_ITEMS_PER_TICK (64), so a single-transaction dump is
        // impossible: the drain must span multiple bounded worker passes.
        seedPrimaryMemories(db, projectIdentity, 150);

        // Pre-rotation state: the corpus was already mirrored under identity A.
        registerProjectShadowEmbedding(
            db,
            projectIdentity,
            synapseConfig("fp-a"),
            "/tmp/shadow-rotate",
        );
        const shadowA = shadowModelId(projectIdentity);
        await flushShadowEmbeddingBacklog(projectIdentity);
        expect(countShadowMemoryRows(db, projectIdentity, shadowA)).toBe(150);

        // Rotation: a new fingerprint registers a brand-new shadow identity. The
        // historical corpus now lacks rows under it and must be re-embedded.
        registerProjectShadowEmbedding(
            db,
            projectIdentity,
            synapseConfig("fp-b"),
            "/tmp/shadow-rotate",
        );
        const shadowB = shadowModelId(projectIdentity);
        expect(shadowB).not.toBe(shadowA);
        expect(getShadowBackfillRemaining(db, projectIdentity).memory).toBe(150);

        let passes = 0;
        const remainingSeen: number[] = [];
        await flushShadowEmbeddingBacklog(projectIdentity, () => {
            passes += 1;
            remainingSeen.push(getShadowBackfillRemaining(db, projectIdentity).memory);
        });

        // Drained to completion under the new identity...
        expect(countShadowMemoryRows(db, projectIdentity, shadowB)).toBe(150);
        expect(getShadowBackfillRemaining(db, projectIdentity).memory).toBe(0);
        // ...incrementally (more than one bounded pass), never one big dump...
        expect(passes).toBeGreaterThanOrEqual(2);
        // ...with the outstanding count monotonically falling to zero.
        expect(remainingSeen[remainingSeen.length - 1]).toBe(0);
        for (let i = 1; i < remainingSeen.length; i++) {
            expect(remainingSeen[i]).toBeLessThanOrEqual(
                remainingSeen[i - 1] ?? Number.MAX_SAFE_INTEGER,
            );
        }
        // The old identity's rows coexist until the 14-day GC ages them out.
        expect(countShadowMemoryRows(db, projectIdentity, shadowA)).toBe(150);
    });

    it("backfills commits alongside memories on rotation", async () => {
        useFakeProviders();
        const db = useTempDb();
        const projectIdentity = "git:shadow-rotate-commits";
        registerProjectEmbedding(
            db,
            projectIdentity,
            localConfig("model-primary"),
            { memoryEnabled: true, gitCommitEnabled: true },
            "/tmp/shadow-rotate-commits",
        );
        upsertCommits(db, projectIdentity, [
            makeGitCommit("c-a", 1000),
            makeGitCommit("c-b", 2000),
        ]);
        const modelId = primaryModelId(projectIdentity);
        saveCommitEmbedding(db, "c-a".padEnd(40, "c-a"), new Float32Array([1, 1]), modelId);
        saveCommitEmbedding(db, "c-b".padEnd(40, "c-b"), new Float32Array([1, 1]), modelId);

        registerProjectShadowEmbedding(
            db,
            projectIdentity,
            synapseConfig("fp-a"),
            "/tmp/shadow-rotate-commits",
        );
        const shadowA = shadowModelId(projectIdentity);
        await flushShadowEmbeddingBacklog(projectIdentity);
        expect(countEmbeddedCommits(db, projectIdentity, shadowA)).toBe(2);

        registerProjectShadowEmbedding(
            db,
            projectIdentity,
            synapseConfig("fp-b"),
            "/tmp/shadow-rotate-commits",
        );
        const shadowB = shadowModelId(projectIdentity);
        expect(getShadowBackfillRemaining(db, projectIdentity).commit).toBe(2);
        await flushShadowEmbeddingBacklog(projectIdentity);
        expect(countEmbeddedCommits(db, projectIdentity, shadowB)).toBe(2);
        expect(getShadowBackfillRemaining(db, projectIdentity).commit).toBe(0);
    });

    it("arms the backfill on a first registration over an existing primary corpus (rotation while down)", async () => {
        useFakeProviders();
        const db = useTempDb();
        const projectIdentity = "git:shadow-cold-start";
        registerProjectEmbedding(
            db,
            projectIdentity,
            localConfig("model-primary"),
            { memoryEnabled: true, gitCommitEnabled: false },
            "/tmp/shadow-cold-start",
        );
        seedPrimaryMemories(db, projectIdentity, 5);

        // No prior shadow registration exists in-memory (e.g. the plugin was down
        // when the fingerprint rotated), but historical primary rows do. Registering
        // the current shadow identity must still detect the gap and backfill it.
        registerProjectShadowEmbedding(
            db,
            projectIdentity,
            synapseConfig("fp-current"),
            "/tmp/shadow-cold-start",
        );
        const shadowModel = shadowModelId(projectIdentity);
        expect(getShadowBackfillRemaining(db, projectIdentity).memory).toBe(5);

        await flushShadowEmbeddingBacklog(projectIdentity);
        expect(countShadowMemoryRows(db, projectIdentity, shadowModel)).toBe(5);
        expect(getShadowBackfillRemaining(db, projectIdentity).memory).toBe(0);
    });

    it("does not enqueue a backfill when the shadow identity is unchanged", async () => {
        useFakeProviders();
        const db = useTempDb();
        const projectIdentity = "git:shadow-unchanged";
        registerProjectEmbedding(
            db,
            projectIdentity,
            localConfig("model-primary"),
            { memoryEnabled: true, gitCommitEnabled: false },
            "/tmp/shadow-unchanged",
        );
        seedPrimaryMemories(db, projectIdentity, 5);
        registerProjectShadowEmbedding(
            db,
            projectIdentity,
            synapseConfig("fp-same"),
            "/tmp/shadow-unchanged",
        );
        const shadowModel = shadowModelId(projectIdentity);
        await flushShadowEmbeddingBacklog(projectIdentity);
        expect(countShadowMemoryRows(db, projectIdentity, shadowModel)).toBe(5);

        // Re-registering the SAME identity (a routine boot/config reload) must not
        // re-arm a backfill: the corpus is already covered under it.
        let passes = 0;
        registerProjectShadowEmbedding(
            db,
            projectIdentity,
            synapseConfig("fp-same"),
            "/tmp/shadow-unchanged",
        );
        await flushShadowEmbeddingBacklog(projectIdentity, () => {
            passes += 1;
        });
        expect(passes).toBe(0);
        expect(getShadowBackfillRemaining(db, projectIdentity).memory).toBe(0);
        expect(countShadowMemoryRows(db, projectIdentity, shadowModel)).toBe(5);
    });

    it("does not enqueue a backfill while the project's config load is untrusted", async () => {
        useFakeProviders();
        const db = useTempDb();
        const projectIdentity = "git:shadow-untrusted";
        registerProjectEmbedding(
            db,
            projectIdentity,
            localConfig("model-primary"),
            { memoryEnabled: true, gitCommitEnabled: false },
            "/tmp/shadow-untrusted",
        );
        seedPrimaryMemories(db, projectIdentity, 5);

        // A degraded config load latches the project after the trusted primary
        // registration; the shadow backfill must respect that latch and not enqueue.
        markProjectLoadUntrusted(projectIdentity);
        registerProjectShadowEmbedding(
            db,
            projectIdentity,
            synapseConfig("fp-a"),
            "/tmp/shadow-untrusted",
        );
        const shadowModel = shadowModelId(projectIdentity);

        let passes = 0;
        await flushShadowEmbeddingBacklog(projectIdentity, () => {
            passes += 1;
        });
        expect(passes).toBe(0);
        expect(countShadowMemoryRows(db, projectIdentity, shadowModel)).toBe(0);
        // The gap is still outstanding; a later trusted registration would clear it.
        expect(getShadowBackfillRemaining(db, projectIdentity).memory).toBe(5);
    });

    it("is idempotent: re-detecting after a completed backfill enqueues no duplicates", async () => {
        useFakeProviders();
        const db = useTempDb();
        const projectIdentity = "git:shadow-idempotent";
        registerProjectEmbedding(
            db,
            projectIdentity,
            localConfig("model-primary"),
            { memoryEnabled: true, gitCommitEnabled: false },
            "/tmp/shadow-idempotent",
        );
        seedPrimaryMemories(db, projectIdentity, 5);
        registerProjectShadowEmbedding(
            db,
            projectIdentity,
            synapseConfig("fp-b"),
            "/tmp/shadow-idempotent",
        );
        const shadowModel = shadowModelId(projectIdentity);
        await flushShadowEmbeddingBacklog(projectIdentity);
        expect(countShadowMemoryRows(db, projectIdentity, shadowModel)).toBe(5);

        // Simulate a process restart: in-memory registrations are gone but the DB
        // (with the completed backfill) persists. Re-registering the same identity
        // runs detection again and must find nothing missing → no enqueue.
        _resetProjectEmbeddingRegistryForTests();
        useFakeProviders();
        registerProjectEmbedding(
            db,
            projectIdentity,
            localConfig("model-primary"),
            { memoryEnabled: true, gitCommitEnabled: false },
            "/tmp/shadow-idempotent",
        );
        let passes = 0;
        registerProjectShadowEmbedding(
            db,
            projectIdentity,
            synapseConfig("fp-b"),
            "/tmp/shadow-idempotent",
        );
        await flushShadowEmbeddingBacklog(projectIdentity, () => {
            passes += 1;
        });
        expect(passes).toBe(0);
        expect(countShadowMemoryRows(db, projectIdentity, shadowModel)).toBe(5);
        expect(getShadowBackfillRemaining(db, projectIdentity).memory).toBe(0);
    });

    it("GC protects the new shadow identity while the old one ages out", async () => {
        useFakeProviders();
        const db = useTempDb();
        const projectIdentity = "git:shadow-gc";
        const now = Date.now();
        registerProjectEmbedding(
            db,
            projectIdentity,
            localConfig("model-primary"),
            { memoryEnabled: true, gitCommitEnabled: false },
            "/tmp/shadow-gc",
        );
        seedPrimaryMemories(db, projectIdentity, 3);

        // Mirror under identity A, then rotate to B and backfill it.
        registerProjectShadowEmbedding(
            db,
            projectIdentity,
            synapseConfig("fp-a"),
            "/tmp/shadow-gc",
        );
        const shadowA = shadowModelId(projectIdentity);
        await flushShadowEmbeddingBacklog(projectIdentity);
        registerProjectShadowEmbedding(
            db,
            projectIdentity,
            synapseConfig("fp-b"),
            "/tmp/shadow-gc",
        );
        const shadowB = shadowModelId(projectIdentity);
        await flushShadowEmbeddingBacklog(projectIdentity);
        expect(countShadowMemoryRows(db, projectIdentity, shadowA)).toBe(3);
        expect(countShadowMemoryRows(db, projectIdentity, shadowB)).toBe(3);

        // Age the OLD shadow identity past the 14-day grace. The new identity is
        // the live shadow registration and must stay protected.
        db.prepare(
            "UPDATE embedding_identity_active SET last_active_at = ? WHERE project_path = ? AND model_id = ?",
        ).run(now - 15 * 24 * 60 * 60 * 1000, projectIdentity, shadowA);

        const swept = sweepStaleEmbeddingIdentitiesForProject(db, projectIdentity, now);
        expect(swept.memoryRowsDeleted).toBe(3);
        // Old identity aged out; new identity (current shadow) is protected.
        expect(countShadowMemoryRows(db, projectIdentity, shadowA)).toBe(0);
        expect(countShadowMemoryRows(db, projectIdentity, shadowB)).toBe(3);
    });

    it("declares shadow chunks drained only after missing keys and stale hashes are repaired", async () => {
        useFakeProviders();
        const db = useTempDb();
        const projectIdentity = "git:shadow-hash-complete";
        const sessionId = "ses-shadow-hash-complete";
        const shadowConfig = synapseConfig("fp-hash-complete");
        registerProjectEmbedding(
            db,
            projectIdentity,
            localConfig("model-primary"),
            { memoryEnabled: true, gitCommitEnabled: false },
            "/tmp/shadow-hash-complete",
        );
        registerProjectShadowEmbedding(
            db,
            projectIdentity,
            shadowConfig,
            "/tmp/shadow-hash-complete",
        );
        recordSessionProjectIdentity(db, sessionId, projectIdentity);
        appendCompartments(db, sessionId, [
            {
                sequence: 0,
                startMessage: 1,
                endMessage: 1,
                startMessageId: "u1",
                endMessageId: "u1",
                title: "Missing shadow window",
                content: "missing",
                p1: "missing",
            },
            {
                sequence: 1,
                startMessage: 2,
                endMessage: 2,
                startMessageId: "u2",
                endMessageId: "u2",
                title: "Stale shadow hash",
                content: "stale",
                p1: "stale",
            },
            {
                sequence: 2,
                startMessage: 3,
                endMessage: 3,
                startMessageId: "u3",
                endMessageId: "u3",
                title: "Clean shadow row",
                content: "clean",
                p1: "clean",
            },
        ]);
        for (const [ordinal, content] of [
            [1, "missing shadow transcript"],
            [2, "stale shadow transcript"],
            [3, "clean shadow transcript"],
        ] as const) {
            const result = db
                .prepare(
                    "INSERT INTO message_history_fts (session_id, message_ordinal, message_id, role, content) VALUES (?, ?, ?, 'user', ?)",
                )
                .run(sessionId, ordinal, `u${ordinal}`, content) as {
                lastInsertRowid: number | bigint;
            };
            recordMessageFtsRowid(db, sessionId, ordinal, result.lastInsertRowid);
        }

        const compartments = getCompartments(db, sessionId);
        const primaryChunk = primaryChunkModelId(projectIdentity);
        const shadowChunk = shadowChunkModelId(projectIdentity);
        const windows = new Map(
            compartments.map((compartment) => [
                compartment.id,
                chunkCanonicalText(
                    buildCanonicalChunkTextFromFts(
                        db,
                        sessionId,
                        compartment.startMessage,
                        compartment.endMessage,
                    ) ?? "",
                    compartment.startMessage,
                    compartment.endMessage,
                    10_000,
                ),
            ]),
        );
        const write = (
            compartmentId: number,
            modelId: string,
            rows: ReturnType<typeof chunkCanonicalText>,
        ) =>
            replaceCompartmentChunkEmbeddings(
                db,
                rows.map((window) => ({
                    compartmentId,
                    sessionId,
                    projectPath: projectIdentity,
                    window,
                    modelId,
                    vector: new Float32Array([1, 0]),
                })),
            );
        for (const compartment of compartments) {
            write(compartment.id, primaryChunk, windows.get(compartment.id) ?? []);
        }
        const [missing, stale, clean] = compartments;
        write(
            stale.id,
            shadowChunk,
            (windows.get(stale.id) ?? []).map((window) => ({
                ...window,
                chunkHash: `old-${window.chunkHash}`,
            })),
        );
        write(clean.id, shadowChunk, windows.get(clean.id) ?? []);

        expect(getShadowBackfillRemaining(db, projectIdentity).chunk).toBe(2);
        expect(getShadowBackfillStopReason(projectIdentity, "chunk")).toBeUndefined();

        // Verify both predicates independently: a stale hash remains outstanding
        // after the missing row is repaired, and the missing row remains outstanding
        // after the stale hash is repaired. An existence-only predicate would
        // incorrectly report no remaining work in the stale-only state.
        write(missing.id, shadowChunk, windows.get(missing.id) ?? []);
        expect(getShadowBackfillRemaining(db, projectIdentity).chunk).toBe(1);
        db.prepare(
            "DELETE FROM compartment_chunk_embeddings WHERE compartment_id = ? AND model_id = ?",
        ).run(missing.id, shadowChunk);
        write(stale.id, shadowChunk, windows.get(stale.id) ?? []);
        expect(getShadowBackfillRemaining(db, projectIdentity).chunk).toBe(1);

        // Restore both defects, then verify that the normal bounded worker uses
        // its rotation-aware selection to discover and replace both rows during
        // routine backfill.
        write(
            stale.id,
            shadowChunk,
            (windows.get(stale.id) ?? []).map((window) => ({
                ...window,
                chunkHash: `old-again-${window.chunkHash}`,
            })),
        );
        registerProjectShadowEmbedding(
            db,
            projectIdentity,
            shadowConfig,
            "/tmp/shadow-hash-complete",
        );
        expect(getShadowBackfillRemaining(db, projectIdentity).chunk).toBe(2);
        await flushShadowEmbeddingBacklog(projectIdentity);

        expect(getShadowBackfillRemaining(db, projectIdentity).chunk).toBe(0);
        expect(getShadowBackfillStopReason(projectIdentity, "chunk")).toBe("drained");
        for (const compartment of compartments) {
            expect(
                chunkEmbeddingWindowsAreCurrent(
                    db,
                    compartment.id,
                    shadowChunk,
                    windows.get(compartment.id) ?? [],
                    projectIdentity,
                ),
            ).toBe(true);
        }
    });

    it("writes a production-seeded primary chunk through the shadow window contract", async () => {
        let primaryCalls = 0;
        let shadowCalls = 0;
        useFakeProviders((config, texts) => {
            if (config.provider === "synapse") shadowCalls += 1;
            else primaryCalls += 1;
            return texts.map((text) => new Float32Array([text.length, 1]));
        });
        const db = useTempDb();
        const projectIdentity = "git:shadow-production-chunk";
        const sessionId = "ses-shadow-production-chunk";
        registerProjectEmbedding(
            db,
            projectIdentity,
            localConfig("model-primary", 512),
            { memoryEnabled: true, gitCommitEnabled: false },
            "/tmp/shadow-production-chunk",
        );
        recordSessionProjectIdentity(db, sessionId, projectIdentity);
        appendCompartments(db, sessionId, [
            {
                sequence: 0,
                startMessage: 1,
                endMessage: 1,
                startMessageId: "a1",
                endMessageId: "a1",
                title: "Production-sized chunk",
                content: "large transcript",
                p1: "large transcript",
            },
        ]);
        const content = Array.from({ length: 2_000 }, (_, index) => `token-${index}`).join(" ");
        const result = db
            .prepare(
                "INSERT INTO message_history_fts (session_id, message_ordinal, message_id, role, content) VALUES (?, 1, 'a1', 'assistant', ?)",
            )
            .run(sessionId, content) as { lastInsertRowid: number | bigint };
        recordMessageFtsRowid(db, sessionId, 1, result.lastInsertRowid);

        expect(await embedUnembeddedCompartmentChunksForProject(db, projectIdentity, 8)).toBe(1);
        expect(primaryCalls).toBeGreaterThan(0);
        registerProjectShadowEmbedding(
            db,
            projectIdentity,
            synapseConfig("fp-production-chunk"),
            "/tmp/shadow-production-chunk",
        );
        expect(getShadowBackfillRemaining(db, projectIdentity).chunk).toBe(1);

        await flushShadowEmbeddingBacklog(projectIdentity);

        const writes = (
            db
                .prepare(
                    "SELECT COUNT(*) AS count FROM compartment_chunk_embeddings WHERE project_path = ? AND model_id = ?",
                )
                .get(projectIdentity, shadowChunkModelId(projectIdentity)) as { count: number }
        ).count;
        expect(shadowCalls).toBe(1);
        expect(writes).toBeGreaterThan(0);
        expect(getShadowBackfillRemaining(db, projectIdentity).chunk).toBe(0);
        expect(getShadowBackfillStopReason(projectIdentity, "chunk")).toBe("drained");
    });

    it("durably latches an unchanged no-progress batch across registrations", async () => {
        let shadowCalls = 0;
        const installProviders = () =>
            useFakeProviders((config, texts) => {
                if (config.provider === "synapse") {
                    shadowCalls += 1;
                    return texts.map(() => null);
                }
                return texts.map((text) => new Float32Array([text.length, 1]));
            });
        installProviders();
        const db = useTempDb();
        const projectIdentity = "git:shadow-durable-stall";
        registerProjectEmbedding(
            db,
            projectIdentity,
            localConfig("model-primary"),
            { memoryEnabled: true, gitCommitEnabled: false },
            "/tmp/shadow-durable-stall",
        );
        seedPrimaryMemories(db, projectIdentity, 1);
        registerProjectShadowEmbedding(
            db,
            projectIdentity,
            synapseConfig("fp-durable-stall"),
            "/tmp/shadow-durable-stall",
        );
        await flushShadowEmbeddingBacklog(projectIdentity);
        expect(shadowCalls).toBe(1);
        expect(listShadowBackfillStalls(db, projectIdentity)).toMatchObject([
            { scope: "memory", writeRefusalReason: "provider_returned_no_vectors" },
        ]);
        const status = formatEmbedStatusText(
            getEmbeddingCoverageStatus(db, projectIdentity, "ses-no-history"),
            { status: "idle" },
        );
        expect(status).toContain(
            "Shadow memory: stalled_no_progress — the provider returned no vectors.",
        );

        _resetProjectEmbeddingRegistryForTests();
        installProviders();
        registerProjectEmbedding(
            db,
            projectIdentity,
            localConfig("model-primary"),
            { memoryEnabled: true, gitCommitEnabled: false },
            "/tmp/shadow-durable-stall",
        );
        registerProjectShadowEmbedding(
            db,
            projectIdentity,
            synapseConfig("fp-durable-stall"),
            "/tmp/shadow-durable-stall",
        );
        await flushShadowEmbeddingBacklog(projectIdentity);

        expect(shadowCalls).toBe(1);
        expect(getShadowBackfillStopReason(projectIdentity, "memory")).toBe("stalled_no_progress");

        const added = insertMemory(db, {
            projectPath: projectIdentity,
            category: "CONSTRAINTS",
            content: "new corpus row changes the durable candidate signature",
        });
        saveEmbedding(db, added.id, new Float32Array([2, 1]), primaryModelId(projectIdentity));
        registerProjectShadowEmbedding(
            db,
            projectIdentity,
            synapseConfig("fp-durable-stall"),
            "/tmp/shadow-durable-stall",
        );
        await flushShadowEmbeddingBacklog(projectIdentity);
        expect(shadowCalls).toBe(2);
    });

    it("surfaces the write guard that rejected an otherwise valid vector", async () => {
        const db = useTempDb();
        const projectIdentity = "git:shadow-write-guard";
        let mutated = false;
        useFakeProviders((config, texts) => {
            if (config.provider === "synapse" && !mutated) {
                mutated = true;
                db.prepare(
                    "UPDATE memories SET normalized_hash = 'changed-in-flight' WHERE project_path = ?",
                ).run(projectIdentity);
            }
            return texts.map((text) => new Float32Array([text.length, 1]));
        });
        registerProjectEmbedding(
            db,
            projectIdentity,
            localConfig("model-primary"),
            { memoryEnabled: true, gitCommitEnabled: false },
            "/tmp/shadow-write-guard",
        );
        seedPrimaryMemories(db, projectIdentity, 1);
        registerProjectShadowEmbedding(
            db,
            projectIdentity,
            synapseConfig("fp-write-guard"),
            "/tmp/shadow-write-guard",
        );
        await flushShadowEmbeddingBacklog(projectIdentity);

        const [stall] = listShadowBackfillStalls(db, projectIdentity);
        expect(stall).toMatchObject({
            scope: "memory",
            writeRefusalReason: "memory_hash_guard_rejected",
        });
        expect(formatShadowBackfillStall(stall!)).toContain(
            "memory normalized-hash guard rejected vectors",
        );
        const coverage = getEmbeddingCoverageStatus(db, projectIdentity, "ses-no-history");
        expect(formatEmbedStatusText(coverage, { status: "idle" })).toContain(
            "the memory normalized-hash guard rejected vectors",
        );
        expect(
            formatEmbedStatusText(
                {
                    ...coverage,
                    shadowBackfillStalls: [
                        {
                            ...stall!,
                            writeRefusalReason: "registration_retired_during_embed",
                        },
                    ],
                },
                { status: "idle" },
            ),
        ).toContain(
            "the shadow registration was retired or replaced while the provider call was in flight",
        );
    });

    it("does not resubmit the same shadow bytes within one hour", async () => {
        let now = Date.now();
        let shadowCalls = 0;
        const installProviders = () => {
            _setShadowBackfillNowForTests(() => now);
            useFakeProviders((config, texts) => {
                if (config.provider === "synapse") {
                    shadowCalls += 1;
                    return texts.map(() => null);
                }
                return texts.map((text) => new Float32Array([text.length, 1]));
            });
        };
        installProviders();
        const db = useTempDb();
        const projectIdentity = "git:shadow-hourly-budget";
        const register = (manualBackfill = false) => {
            registerProjectEmbedding(
                db,
                projectIdentity,
                localConfig("model-primary"),
                { memoryEnabled: true, gitCommitEnabled: false },
                "/tmp/shadow-hourly-budget",
            );
            registerProjectShadowEmbedding(
                db,
                projectIdentity,
                synapseConfig("fp-hourly-budget"),
                "/tmp/shadow-hourly-budget",
                { manualBackfill },
            );
        };
        register();
        seedPrimaryMemories(db, projectIdentity, 1);
        registerProjectShadowEmbedding(
            db,
            projectIdentity,
            synapseConfig("fp-hourly-budget"),
            "/tmp/shadow-hourly-budget",
        );
        await flushShadowEmbeddingBacklog(projectIdentity);
        expect(shadowCalls).toBe(1);

        _resetProjectEmbeddingRegistryForTests();
        now += 30 * 60 * 1000;
        installProviders();
        register(true);
        await flushShadowEmbeddingBacklog(projectIdentity);
        expect(shadowCalls).toBe(1);
        expect(listShadowBackfillStalls(db, projectIdentity)).toMatchObject([
            { scope: "memory", writeRefusalReason: "duplicate_submission_budget" },
        ]);

        _resetProjectEmbeddingRegistryForTests();
        now += 31 * 60 * 1000;
        installProviders();
        register(true);
        await flushShadowEmbeddingBacklog(projectIdentity);
        expect(shadowCalls).toBe(2);
    });
});
