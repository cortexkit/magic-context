import { afterEach, describe, expect, it, spyOn } from "bun:test";
import { createHash } from "node:crypto";
import { rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import type { EmbeddingConfig } from "../../config/schema/magic-context";
import { formatEmbedStatusText } from "../../hooks/magic-context/format-embed-status";
import { getMagicContextStorageDir } from "../../shared/data-path";
import { setEmbeddingSessionBusy } from "../../shared/embedding-activity";
import * as logger from "../../shared/logger";
import { Database } from "../../shared/sqlite";
import { createTestTempDirFromPath } from "../../shared/test-temp-dir";
import { createCtxSearchTools } from "../../tools/ctx-search/tools";
import { createChunkEmbeddingWriter } from "./chunk-embedding-writer";
import {
    chunkCanonicalText,
    loadCompartmentChunkEmbeddingsForSearch,
    replaceCompartmentChunkEmbeddings,
} from "./compartment-chunk-embedding";
import { appendCompartments, getCompartments } from "./compartment-storage";
import type { GitCommit } from "./git-commits/git-log-reader";
import {
    countEmbeddedCommits,
    saveCommitEmbedding,
} from "./git-commits/storage-git-commit-embeddings";
import { upsertCommits } from "./git-commits/storage-git-commits";
import { acquireGitSweepLease, releaseGitSweepLease } from "./git-commits/sweep-coordinator";
import { getEmbeddingProviderIdentity } from "./memory/embedding-identity";
import type { EmbeddingProvider, EmbeddingPurpose } from "./memory/embedding-provider";
import {
    getSynapseLaneIdentity,
    SynapseEmbeddingProvider,
    type SynapseLaneMetadata,
} from "./memory/embedding-synapse";
import {
    __resetLocalEmbeddingPoolingForTests,
    __setLocalEmbeddingPoolingForTests,
    preflightLocalEmbeddingPooling,
} from "./memory/local-embedding-pooling";
import { insertMemory, updateMemoryStatus } from "./memory/storage-memory";
import {
    getStoredModelId,
    loadAllEmbeddings,
    saveEmbedding,
} from "./memory/storage-memory-embeddings";
import { backfillMessageFtsRowidMapBatch, recordMessageFtsRowid } from "./message-fts-rowid-map";
import {
    _resetProjectEmbeddingRegistryForTests,
    _setChunkScopeRepairNowForTests,
    _setShadowBackfillNowForTests,
    _setTestProviderFactoryForProject,
    drainCommitBacklogForProject,
    drainProjectEmbeddingIdentityMaintenance,
    drainStaleEmbeddingIdentitiesForProject,
    embedSessionCompartmentChunks,
    embedShadowTextForProject,
    embedTextForProject,
    embedUnembeddedCompartmentChunksForProject,
    embedUnembeddedMemoriesForProject,
    enqueueShadowEmbeddingItems,
    flushShadowEmbeddingBacklog,
    getEmbeddingCoverageStatus,
    getProjectEmbeddingSnapshot,
    getShadowBackfillRemaining,
    getShadowBackfillStopReason,
    getShadowEmbeddingMeasurementCohort,
    markProjectLoadUntrusted,
    registerProjectEmbedding,
    registerProjectInObservationMode,
    registerProjectShadowEmbedding,
    sweepAllRegisteredProjects,
    sweepStaleEmbeddingIdentitiesForProject,
    TestProviderFactoryRequiredError,
    unregisterProjectShadowEmbedding,
} from "./project-embedding-registry";
import {
    hasMisScopedCompartmentChunkEmbeddingsForProject,
    MIS_SCOPED_PROJECT_CHUNK_IDS_SQL,
    recordSessionProjectIdentity,
    repairMisScopedCompartmentChunkEmbeddingsForProject,
} from "./session-project-storage";
import { closeDatabase, openDatabase } from "./storage";
import { getDatabasePath } from "./storage-db";
import { beginSynapseBatchLedger } from "./storage-embedding-measurements";

class FakeEmbeddingProvider implements EmbeddingProvider {
    readonly modelId: string;
    disposed = false;

    constructor(modelId: string) {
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
        return new Float32Array([text.length, this.modelId.length]);
    }

    async embedBatch(
        texts: string[],
        _signal?: AbortSignal,
        _purpose?: EmbeddingPurpose,
    ): Promise<Float32Array[]> {
        return texts.map((text) => new Float32Array([text.length, this.modelId.length]));
    }

    async dispose(): Promise<void> {
        this.disposed = true;
    }

    isLoaded(): boolean {
        return true;
    }
}

function localConfig(model: string, maxInputTokens?: number): EmbeddingConfig {
    return {
        provider: "local",
        model,
        ...(maxInputTokens !== undefined ? { max_input_tokens: maxInputTokens } : {}),
    };
}

function installSynapseEpochFixture() {
    const model = "gte-modernbert-base-f16";
    const fingerprint = "fp-epoch-change";
    const requests: Array<{ method: string; requiredEpoch: number }> = [];
    const providers: SynapseEmbeddingProvider[] = [];
    let servedEpoch = 1;
    _setTestProviderFactoryForProject((config) => {
        const { synapse_table_epoch: tableEpoch } = config as { synapse_table_epoch: number };
        const provider = new SynapseEmbeddingProvider({
            connectionFile: "fixture",
            projectRoot: "/repo",
            session: "test:epoch-change",
            model,
            fingerprint,
            tableEpoch,
            descriptor: { lane: model, max_tokens: 512, max_tokens_source: "catalog", warm: true },
            clientFactory: async () => ({
                async call<Response>(_module: string, method: string, params?: unknown) {
                    type Item = { id: string; text: string };
                    const request = params as Item & { items: Item[]; required_epoch: number };
                    if (method !== "embed.batch" && method !== "embed.query") {
                        throw new Error(`unexpected method ${method}`);
                    }
                    requests.push({ method, requiredEpoch: request.required_epoch });
                    const items = method === "embed.batch" ? request.items : [request];
                    return {
                        fingerprint,
                        table_epoch: servedEpoch,
                        dims: 2,
                        payload: {
                            vectors: items.map(({ id, text }) => {
                                const digest = createHash("sha256").update(text).digest("hex");
                                return {
                                    id,
                                    vector: [servedEpoch, 1],
                                    submitted_sha256: digest,
                                    content_sha256: digest,
                                };
                            }),
                            truncation_disclosures: items.map(() => ({
                                submitted_tokens: 2,
                                effective_tokens: 2,
                                truncated: false,
                            })),
                        },
                    } as Response;
                },
                close() {},
            }),
        });
        providers.push(provider);
        return provider;
    });
    return {
        config: (epoch: number) =>
            ({
                provider: "synapse",
                model,
                synapse_fingerprint: fingerprint,
                synapse_table_epoch: epoch,
                synapse_dims: 2,
            }) as unknown as EmbeddingConfig,
        requests,
        providers,
        advanceEpoch: () => {
            servedEpoch = 2;
        },
    };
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

function currentModelId(projectIdentity: string): string {
    return getProjectEmbeddingSnapshot(projectIdentity)?.modelId ?? "off";
}

function currentChunkModelId(projectIdentity: string): string {
    return getProjectEmbeddingSnapshot(projectIdentity)?.chunkModelId ?? "off";
}

function countRows(
    db: NonNullable<ReturnType<typeof openDatabase>>,
    sql: string,
    ...params: unknown[]
): number {
    return (db.prepare(sql).get(...params) as { count: number }).count;
}

function insertMappedFtsRow(
    db: NonNullable<ReturnType<typeof openDatabase>>,
    sessionId: string,
    ordinal: number,
    messageId: string,
    role: "user" | "assistant",
    content: string,
): void {
    const result = db
        .prepare(
            "INSERT INTO message_history_fts (session_id, message_ordinal, message_id, role, content) VALUES (?, ?, ?, ?, ?)",
        )
        .run(sessionId, ordinal, messageId, role, content) as {
        lastInsertRowid: number | bigint;
    };
    recordMessageFtsRowid(db, sessionId, ordinal, result.lastInsertRowid);
}

function seedCompartmentWithFts(
    db: NonNullable<ReturnType<typeof openDatabase>>,
    sessionId: string,
): number {
    appendCompartments(db, sessionId, [
        {
            sequence: 0,
            startMessage: 1,
            endMessage: 2,
            startMessageId: "u1",
            endMessageId: "a2",
            title: "Hydraulic backpressure",
            content: "P1 content",
            p1: "P1 content",
        },
    ]);
    insertMappedFtsRow(
        db,
        sessionId,
        1,
        `${sessionId}-u1`,
        "user",
        "How do we avoid saturating the queue?",
    );
    insertMappedFtsRow(
        db,
        sessionId,
        2,
        `${sessionId}-a2`,
        "assistant",
        "Use backpressure and bounded drains.",
    );
    return getCompartments(db, sessionId)[0].id;
}

function seedManyCompartmentsWithFts(
    db: NonNullable<ReturnType<typeof openDatabase>>,
    sessionId: string,
    count: number,
): void {
    for (let i = 0; i < count; i++) {
        const start = i * 2 + 1;
        const end = start + 1;
        appendCompartments(db, sessionId, [
            {
                sequence: i,
                startMessage: start,
                endMessage: end,
                startMessageId: `u${start}`,
                endMessageId: `a${end}`,
                title: `Compartment ${i}`,
                content: `P1 content ${i}`,
                p1: `P1 content ${i}`,
            },
        ]);
        insertMappedFtsRow(
            db,
            sessionId,
            start,
            `${sessionId}-u${start}`,
            "user",
            `Question ${i}?`,
        );
        insertMappedFtsRow(db, sessionId, end, `${sessionId}-a${end}`, "assistant", `Answer ${i}.`);
    }
}

/**
 * Seed one compartment whose single assistant message is huge, so its canonical
 * chunk text is one oversized line that chunkCanonicalText splits into many
 * windows — the #207 batching case.
 */
function seedOversizedCompartmentWithFts(
    db: NonNullable<ReturnType<typeof openDatabase>>,
    sessionId: string,
): number {
    appendCompartments(db, sessionId, [
        {
            sequence: 0,
            startMessage: 1,
            endMessage: 1,
            startMessageId: "a1",
            endMessageId: "a1",
            title: "Giant dump",
            content: "P1 content",
            p1: "P1 content",
        },
    ]);
    // ~6000 words ≈ thousands of tokens » the default chunk budget, all in one
    // assistant message → one oversized canonical line.
    const huge = Array.from({ length: 6000 }, (_, i) => `word${i}`).join(" ");
    insertMappedFtsRow(db, sessionId, 1, `${sessionId}-a1`, "assistant", huge);
    return getCompartments(db, sessionId)[0].id;
}

describe("project embedding registry", () => {
    const tempDirs: string[] = [];
    const originalXdgDataHome = process.env.XDG_DATA_HOME;
    const originalHfEndpoint = process.env.HF_ENDPOINT;

    function useTempDb() {
        const dir = createTestTempDirFromPath(join(tmpdir(), "project-embedding-registry-"));
        tempDirs.push(dir);
        process.env.XDG_DATA_HOME = dir;
        const db = openDatabase();
        // These fixtures model upgraded stores; do not depend on startup completing synchronously.
        if (db) backfillMessageFtsRowidMapBatch(db);
        return db;
    }

    afterEach(() => {
        _resetProjectEmbeddingRegistryForTests();
        __resetLocalEmbeddingPoolingForTests();
        closeDatabase();
        if (originalXdgDataHome === undefined) delete process.env.XDG_DATA_HOME;
        else process.env.XDG_DATA_HOME = originalXdgDataHome;
        if (originalHfEndpoint === undefined) delete process.env.HF_ENDPOINT;
        else process.env.HF_ENDPOINT = originalHfEndpoint;
        for (const dir of tempDirs) {
            try {
                rmSync(dir, { recursive: true, force: true, maxRetries: 10, retryDelay: 100 });
            } catch {
                /* Ignore EBUSY on Windows */
            }
        }
        tempDirs.length = 0;
    });

    it("keeps a disclosed truncated chunk incomplete while persisting sibling rows", async () => {
        const db = useTempDb();
        const projectIdentity = "git:synapse-truncated-row";
        const sessionId = "session-synapse-truncated-row";
        const fingerprint = "fp-synapse-wire";
        const metadata: SynapseLaneMetadata = {
            model: "gte-modernbert-base-f16",
            fingerprint,
            table_epoch: 4,
            max_tokens: 512,
            max_tokens_source: "worker_bucket",
            bucket_ladder: [128, 256, 512],
            dims: 2,
            dtype: "f16",
            device_class: "ane",
            certified: true,
            warm_load_cost_hint_ms: 9,
            laneIdentity: getSynapseLaneIdentity("gte-modernbert-base-f16", fingerprint),
        };
        _setTestProviderFactoryForProject(
            () =>
                new SynapseEmbeddingProvider({
                    connectionFile: "fixture",
                    projectRoot: "/repo",
                    session: "test:truncated-row",
                    metadata,
                    clientFactory: async () => ({
                        async call(_module: string, method: string, params?: unknown) {
                            if (method !== "embed.batch") {
                                throw new Error(`unexpected method ${method}`);
                            }
                            const items = (params as { items: Array<{ id: string; text: string }> })
                                .items;
                            return {
                                result: {
                                    fingerprint,
                                    table_epoch: 4,
                                    dims: 2,
                                    payload: {
                                        vectors: items.map((item, index) => ({
                                            id: item.id,
                                            vector: [item.text.length, 1],
                                            submitted_sha256: createHash("sha256")
                                                .update(item.text)
                                                .digest("hex"),
                                            content_sha256: createHash("sha256")
                                                .update(
                                                    index === 0 ? item.text.slice(0, 8) : item.text,
                                                )
                                                .digest("hex"),
                                        })),
                                        truncation_disclosures: items.map((_item, index) => ({
                                            submitted_tokens: 16,
                                            effective_tokens: index === 0 ? 8 : 16,
                                            truncated: index === 0,
                                        })),
                                    },
                                },
                            };
                        },
                        close() {},
                    }),
                }),
        );
        const descriptor = {
            lane: metadata.model,
            device_class: "ane",
            max_tokens: 512,
            max_tokens_source: "worker_bucket" as const,
            bucket_ladder: [128, 256, 512],
            dims: 2,
            dtype: "f16",
            certified: true,
            warm_load_cost_hint_ms: 9,
            warm: true,
        };
        registerProjectEmbedding(
            db,
            projectIdentity,
            {
                provider: "synapse",
                model: metadata.model,
                max_input_tokens: 512,
                synapse_connection_file: "fixture",
                synapse_fingerprint: fingerprint,
                synapse_table_epoch: 4,
                synapse_dims: 2,
                synapse_descriptor: descriptor,
            } as unknown as EmbeddingConfig,
            { memoryEnabled: true, gitCommitEnabled: false },
            "/repo",
        );
        seedManyCompartmentsWithFts(db, sessionId, 2);
        const compartments = getCompartments(db, sessionId);

        const outcome = await embedSessionCompartmentChunks(db, projectIdentity, sessionId, {
            batchSize: 2,
        });

        expect(outcome).toMatchObject({ status: "stalled", embedded: 1, failed: 1 });
        const rows = await loadCompartmentChunkEmbeddingsForSearch(
            db,
            sessionId,
            projectIdentity,
            currentChunkModelId(projectIdentity),
        );
        expect(rows.map((row) => row.compartmentId)).toEqual([compartments[1].id]);
        const coverage = getEmbeddingCoverageStatus(db, projectIdentity, sessionId);
        expect(coverage).toMatchObject({
            session: { embedded: 1, total: 2 },
            synapseDescriptor: descriptor,
        });
        expect(formatEmbedStatusText(coverage, { status: "idle" })).toContain(
            "Synapse — lane=gte-modernbert-base-f16; device_class=ane; max_tokens=512 (worker_bucket); certified=true; warm=yes; warm_load_cost_hint_ms=9",
        );
        const persisted = db
            .prepare(
                "SELECT provenance_json AS provenanceJson FROM embedding_registrations WHERE project_path = ?",
            )
            .get(projectIdentity) as { provenanceJson: string };
        expect(JSON.parse(persisted.provenanceJson)).toMatchObject({
            capability_descriptor: descriptor,
        });
    });

    it("keeps query instructions out of stored-vector identities and folds document prefixes in", () => {
        const db = useTempDb();
        const projectIdentity = "git:prefix-identity";
        const features = { memoryEnabled: true, gitCommitEnabled: true };
        const baseConfig: EmbeddingConfig = {
            provider: "openai-compatible",
            model: "qwen/qwen3-embedding-8b:free",
            endpoint: "https://openrouter.ai/api/v1",
        };

        const withFamilyDefault = registerProjectEmbedding(
            db,
            projectIdentity,
            baseConfig,
            features,
            "/repo",
        );
        const withQueryDisabled = registerProjectEmbedding(
            db,
            projectIdentity,
            { ...baseConfig, query_instruction: false },
            features,
            "/repo",
        );
        const withCustomQuery = registerProjectEmbedding(
            db,
            projectIdentity,
            { ...baseConfig, query_instruction: "Instruct: custom\nQuery: " },
            features,
            "/repo",
        );
        const withDocumentPrefix = registerProjectEmbedding(
            db,
            projectIdentity,
            { ...baseConfig, document_prefix: "search_document: " },
            features,
            "/repo",
        );

        expect(withQueryDisabled.modelId).toBe(withFamilyDefault.modelId);
        expect(withQueryDisabled.chunkModelId).toBe(withFamilyDefault.chunkModelId);
        expect(withCustomQuery.modelId).toBe(withFamilyDefault.modelId);
        expect(withCustomQuery.chunkModelId).toBe(withFamilyDefault.chunkModelId);
        expect(withDocumentPrefix.modelId).not.toBe(withFamilyDefault.modelId);
        expect(withDocumentPrefix.chunkModelId).not.toBe(withFamilyDefault.chunkModelId);
    });

    it("keeps memory and chunk identities byte-identical across HF_ENDPOINT mirrors", () => {
        const db = useTempDb();
        const config = localConfig("Xenova/all-MiniLM-L6-v2");
        const features = { memoryEnabled: true, gitCommitEnabled: true };

        delete process.env.HF_ENDPOINT;
        const defaultEndpoint = registerProjectEmbedding(
            db,
            "identity-default-endpoint",
            config,
            features,
            "/repo",
        );
        process.env.HF_ENDPOINT = "https://mirror.example/";
        const mirrorEndpoint = registerProjectEmbedding(
            db,
            "identity-mirror-endpoint",
            config,
            features,
            "/repo",
        );

        expect({
            memory: mirrorEndpoint.modelId,
            chunk: mirrorEndpoint.chunkModelId,
        }).toEqual({
            memory: defaultEndpoint.modelId,
            chunk: defaultEndpoint.chunkModelId,
        });
    });

    it("keeps the legacy local identity active when pooling metadata fetch fails", async () => {
        const db = useTempDb();
        const model = "fixture/offline-local-pooling";
        const projectIdentity = "offline-local-pooling";
        const modelCacheDir = join(getMagicContextStorageDir(), "models");
        const config = localConfig(model);
        const legacyIdentity = getEmbeddingProviderIdentity(config);
        __setLocalEmbeddingPoolingForTests(model, null);

        const metadata = await preflightLocalEmbeddingPooling(model, {
            modelCacheDir,
            fetcher: async () => {
                throw new Error("network is unavailable");
            },
            logger: () => {},
        });
        expect(metadata).toMatchObject({
            status: "unresolved",
            pooling: "mean",
            normalize: true,
        });

        const registered = registerProjectEmbedding(
            db,
            projectIdentity,
            config,
            { memoryEnabled: true, gitCommitEnabled: true },
            "/repo",
        );
        expect(registered.modelId).toBe(legacyIdentity);
        expect(registered.chunkModelId).not.toBe("off");
        expect(
            countRows(
                db,
                "SELECT count(*) AS count FROM embedding_identity_active WHERE project_path = ?",
                projectIdentity,
            ),
        ).toBeGreaterThan(0);
        expect(
            countRows(
                db,
                "SELECT count(*) AS count FROM embedding_registrations WHERE project_path = ?",
                projectIdentity,
            ),
        ).toBeGreaterThan(0);
    });

    it("keeps a resolved unsupported local pooling declaration inactive", () => {
        const db = useTempDb();
        const model = "fixture/unsupported-local-pooling";
        const projectIdentity = "unsupported-local-pooling";
        __setLocalEmbeddingPoolingForTests(model, {
            status: "unsupported",
            normalize: false,
            declared: true,
            reason: "unsupported declared pooling mode pooling_mode_max_tokens",
        });

        const registered = registerProjectEmbedding(
            db,
            projectIdentity,
            localConfig(model),
            { memoryEnabled: true, gitCommitEnabled: true },
            "/repo",
        );
        expect(registered.modelId).toBe("off");
        expect(registered.chunkModelId).toBe("off");
        expect(
            countRows(
                db,
                "SELECT count(*) AS count FROM embedding_identity_active WHERE project_path = ?",
                projectIdentity,
            ),
        ).toBe(0);
    });

    it("switches once from the legacy identity after a later CLS metadata fetch", async () => {
        const db = useTempDb();
        const model = "fixture/retry-local-pooling";
        const projectIdentity = "retry-local-pooling";
        const modelCacheDir = join(getMagicContextStorageDir(), "models");
        const config = localConfig(model);
        const legacyIdentity = getEmbeddingProviderIdentity(config);
        __setLocalEmbeddingPoolingForTests(model, null);

        expect(
            await preflightLocalEmbeddingPooling(model, {
                modelCacheDir,
                fetcher: async () => {
                    throw new Error("offline once");
                },
                logger: () => {},
            }),
        ).toMatchObject({ status: "unresolved", pooling: "mean", normalize: true });
        const legacy = registerProjectEmbedding(
            db,
            projectIdentity,
            config,
            { memoryEnabled: true, gitCommitEnabled: true },
            "/repo",
        );
        expect(legacy.modelId).toBe(legacyIdentity);

        const successfulFetch = async (url: string): Promise<Response> => {
            if (url.endsWith("/modules.json")) {
                return Response.json([
                    {
                        idx: 0,
                        name: "pool",
                        path: "1_Pooling",
                        type: "sentence_transformers.models.Pooling",
                    },
                    {
                        idx: 1,
                        name: "normalize",
                        path: "2_Normalize",
                        type: "sentence_transformers.models.Normalize",
                    },
                ]);
            }
            if (url.endsWith("/1_Pooling/config.json")) {
                return Response.json({
                    pooling_mode_cls_token: true,
                    pooling_mode_mean_tokens: false,
                    pooling_mode_max_tokens: false,
                    pooling_mode_lasttoken: false,
                });
            }
            return new Response("not found", { status: 404 });
        };
        expect(
            await preflightLocalEmbeddingPooling(model, {
                modelCacheDir,
                fetcher: successfulFetch,
                logger: () => {},
            }),
        ).toMatchObject({ status: "ready", pooling: "cls", normalize: true });

        const cls = registerProjectEmbedding(
            db,
            projectIdentity,
            config,
            { memoryEnabled: true, gitCommitEnabled: true },
            "/repo",
        );
        const repeated = registerProjectEmbedding(
            db,
            projectIdentity,
            config,
            { memoryEnabled: true, gitCommitEnabled: true },
            "/repo",
        );
        expect(cls.modelId).not.toBe(legacy.modelId);
        expect(cls.chunkModelId).not.toBe(legacy.chunkModelId);
        expect(repeated.modelId).toBe(cls.modelId);
        expect(repeated.generation).toBe(cls.generation);
    });

    it("pins provider and runtime identity goldens", () => {
        const db = useTempDb();
        const features = { memoryEnabled: true, gitCommitEnabled: true };
        const local = registerProjectEmbedding(
            db,
            "golden-local",
            { provider: "local", model: "Xenova/all-MiniLM-L6-v2" },
            features,
            "/repo",
        );
        const openai = registerProjectEmbedding(
            db,
            "golden-openai",
            {
                provider: "openai-compatible",
                model: "text-embedding-3-small",
                endpoint: "https://example.test/v1",
                api_key: "secret",
                input_type: "passage",
                truncate: "END",
            },
            features,
            "/repo",
        );
        const off = registerProjectEmbedding(
            db,
            "golden-off",
            { provider: "off" },
            features,
            "/repo",
        );
        expect({
            providerIdentity: local.providerIdentity,
            runtimeFingerprint: local.runtimeFingerprint,
        }).toEqual({
            providerIdentity: "embedding-provider:ac1a4f8f0674f430a6c85a0e1a43a86a",
            runtimeFingerprint:
                "embedding-provider:ac1a4f8f0674f430a6c85a0e1a43a86a:4bc2bab437bc88bc",
        });
        expect({
            providerIdentity: openai.providerIdentity,
            runtimeFingerprint: openai.runtimeFingerprint,
        }).toEqual({
            providerIdentity: "embedding-provider:efd9edf1dbe1d83cef0860fb93475cb4",
            runtimeFingerprint:
                "embedding-provider:efd9edf1dbe1d83cef0860fb93475cb4:9b840cd5c05319d9",
        });
        expect({
            providerIdentity: off.providerIdentity,
            runtimeFingerprint: off.runtimeFingerprint,
        }).toEqual({
            providerIdentity: "embedding-provider:off",
            runtimeFingerprint: "embedding-provider:off",
        });
    });

    it("fails closed before a test constructs a provider without a factory (#388)", () => {
        expect(process.env.MAGIC_CONTEXT_TEST_DATA_DIR).toBeTruthy();

        let thrown: unknown;
        try {
            registerProjectShadowEmbedding(
                useTempDb(),
                "git:no-test-provider-factory",
                {
                    provider: "synapse",
                    model: "test-synapse-model",
                    synapse_fingerprint: "test-fingerprint",
                    synapse_table_epoch: 1,
                    synapse_dims: 8,
                } as unknown as EmbeddingConfig,
                "/tmp/no-test-provider-factory",
            );
        } catch (error) {
            thrown = error;
        }

        expect(thrown).toBeInstanceOf(TestProviderFactoryRequiredError);
        expect(thrown).toMatchObject({
            name: "TestProviderFactoryRequiredError",
            message:
                "test constructed a network-capable embedding provider without a test factory — install _setTestProviderFactoryForProject or set embedding.provider off in the fixture",
        });
    });

    it("keeps provider off as a clean null without a test factory", async () => {
        const db = useTempDb();
        registerProjectEmbedding(
            db,
            "git:test-provider-off",
            { provider: "off" },
            { memoryEnabled: true, gitCommitEnabled: false },
            "/tmp/test-provider-off",
        );

        await expect(
            embedTextForProject("git:test-provider-off", "not embedded"),
        ).resolves.toBeNull();
    });

    it("default local config keeps the current runtime golden without a dtype-only re-embed (#259)", () => {
        const db = useTempDb();
        const features = { memoryEnabled: true, gitCommitEnabled: true };
        const noDtype = registerProjectEmbedding(
            db,
            "golden-local-nodtype",
            { provider: "local", model: "Xenova/all-MiniLM-L6-v2" },
            features,
            "/repo",
        );
        // Must match the runtime-versioned golden above. Omitting local_dtype
        // does not add another identity term because fp32 remains the default.
        expect(noDtype.providerIdentity).toBe(
            "embedding-provider:ac1a4f8f0674f430a6c85a0e1a43a86a",
        );
    });

    it("a non-default local_dtype folds into the identity and differs from the default (#259)", () => {
        const db = useTempDb();
        const features = { memoryEnabled: true, gitCommitEnabled: true };
        const withDtype = registerProjectEmbedding(
            db,
            "golden-local-q8",
            {
                provider: "local",
                model: "Xenova/paraphrase-multilingual-MiniLM-L12-v2",
                local_dtype: "q8",
            },
            features,
            "/repo",
        );
        const sameModelNoDtype = registerProjectEmbedding(
            db,
            "golden-local-multilingual-nodtype",
            {
                provider: "local",
                model: "Xenova/paraphrase-multilingual-MiniLM-L12-v2",
            },
            features,
            "/repo",
        );
        // A non-default dtype must produce a DIFFERENT identity than the same
        // model without a dtype — otherwise switching dtype would mix vector
        // spaces instead of re-embedding.
        expect(withDtype.providerIdentity).not.toBe(sameModelNoDtype.providerIdentity);
        // And the dtype must actually participate (identity changes with dtype).
        const withFp32 = registerProjectEmbedding(
            db,
            "golden-local-multilingual-fp32",
            {
                provider: "local",
                model: "Xenova/paraphrase-multilingual-MiniLM-L12-v2",
                local_dtype: "fp32",
            },
            features,
            "/repo",
        );
        // fp32 is the default, so an explicit fp32 must match the no-dtype
        // identity (default behavior preserved exactly).
        expect(withFp32.providerIdentity).toBe(sameModelNoDtype.providerIdentity);
    });

    it("takes a BEGIN IMMEDIATE write lock while registering a project", () => {
        const db = useTempDb();
        const calls: string[] = [];
        const originalExec = db.exec.bind(db);
        (db as unknown as { exec: (sql: string) => unknown }).exec = (sql: string) => {
            calls.push(sql);
            return originalExec(sql);
        };

        registerProjectEmbedding(
            db,
            "git:test",
            localConfig("model-a"),
            { memoryEnabled: false, gitCommitEnabled: false },
            "/repo/project",
        );

        expect(calls).toContain("BEGIN IMMEDIATE");
        expect(calls).toContain("COMMIT");
    });

    it("drainCommitBacklogForProject embeds pre-indexed commits with no new git log work", async () => {
        _setTestProviderFactoryForProject(
            (config) =>
                new FakeEmbeddingProvider(config.provider === "local" ? config.model : "off"),
        );
        const db = useTempDb();
        const projectIdentity = "git:commit-backlog";
        upsertCommits(db, projectIdentity, [
            makeGitCommit("backlog-a", 1000),
            makeGitCommit("backlog-b", 2000),
        ]);
        registerProjectEmbedding(
            db,
            projectIdentity,
            localConfig("model-commits"),
            { memoryEnabled: true, gitCommitEnabled: true },
            "/tmp/commits",
        );

        expect(countEmbeddedCommits(db, projectIdentity, currentModelId(projectIdentity))).toBe(0);
        const drained = await drainCommitBacklogForProject(
            db,
            projectIdentity,
            Date.now() + 60_000,
        );
        expect(drained).toBe(2);
        expect(countEmbeddedCommits(db, projectIdentity, currentModelId(projectIdentity))).toBe(2);
    });

    it("drainCommitBacklogForProject skips when git commit indexing is disabled", async () => {
        _setTestProviderFactoryForProject(
            (config) =>
                new FakeEmbeddingProvider(config.provider === "local" ? config.model : "off"),
        );
        const db = useTempDb();
        const projectIdentity = "git:commits-off";
        upsertCommits(db, projectIdentity, [makeGitCommit("off-a", 1000)]);
        registerProjectEmbedding(
            db,
            projectIdentity,
            localConfig("model-commits"),
            { memoryEnabled: true, gitCommitEnabled: false },
            "/tmp/commits-off",
        );

        const drained = await drainCommitBacklogForProject(
            db,
            projectIdentity,
            Date.now() + 60_000,
        );
        expect(drained).toBe(0);
        expect(countEmbeddedCommits(db, projectIdentity, currentModelId(projectIdentity))).toBe(0);
    });

    it("drainCommitBacklogForProject short-circuits when the git sweep lease is held", async () => {
        _setTestProviderFactoryForProject(
            (config) =>
                new FakeEmbeddingProvider(config.provider === "local" ? config.model : "off"),
        );
        const db = useTempDb();
        const projectIdentity = "git:lease-block";
        upsertCommits(db, projectIdentity, [makeGitCommit("lease-a", 1000)]);
        registerProjectEmbedding(
            db,
            projectIdentity,
            localConfig("model-commits"),
            { memoryEnabled: true, gitCommitEnabled: true },
            "/tmp/lease",
        );

        const holder = acquireGitSweepLease(db, projectIdentity, "other-holder");
        expect(holder.acquired).toBe(true);

        const drained = await drainCommitBacklogForProject(
            db,
            projectIdentity,
            Date.now() + 60_000,
        );
        expect(drained).toBe(0);
        expect(countEmbeddedCommits(db, projectIdentity, currentModelId(projectIdentity))).toBe(0);

        if (holder.acquired) {
            releaseGitSweepLease(db, projectIdentity, holder.holderId);
        }
    });

    it("keeps independent snapshots and providers for two projects in one process", async () => {
        _setTestProviderFactoryForProject(
            (config) =>
                new FakeEmbeddingProvider(config.provider === "local" ? config.model : "off"),
        );

        registerProjectEmbedding(
            useTempDb(),
            "git:project-a",
            localConfig("model-a"),
            { memoryEnabled: true, gitCommitEnabled: false },
            "/tmp/a",
        );
        registerProjectEmbedding(
            openDatabase(),
            "git:project-b",
            localConfig("model-b-long"),
            { memoryEnabled: true, gitCommitEnabled: true },
            "/tmp/b",
        );

        const first = getProjectEmbeddingSnapshot("git:project-a");
        const second = getProjectEmbeddingSnapshot("git:project-b");
        const firstVector = await embedTextForProject("git:project-a", "hello");
        const secondVector = await embedTextForProject("git:project-b", "hello");

        expect(first?.projectIdentity).toBe("git:project-a");
        expect(first?.sourceDirectory).toBe("/tmp/a");
        expect(first?.enabled).toBe(true);
        expect(first?.gitCommitEnabled).toBe(false);
        expect(second?.projectIdentity).toBe("git:project-b");
        expect(second?.sourceDirectory).toBe("/tmp/b");
        expect(second?.enabled).toBe(true);
        expect(second?.gitCommitEnabled).toBe(true);
        expect(firstVector?.modelId).not.toBe(secondVector?.modelId);
        expect(firstVector?.vector[1]).not.toBe(secondVector?.vector[1]);
    });

    it("uses observation:<sha> fingerprints and disables runtime reads for corrupt first-time config", () => {
        const snapshot = registerProjectInObservationMode(
            useTempDb(),
            "git:corrupt",
            "/tmp/corrupt",
            { provider: "off" },
            "embedding config parse failed",
        );

        expect(snapshot.runtimeFingerprint).toMatch(/^observation:[0-9a-f]+$/);
        expect(snapshot.enabled).toBe(false);
        expect(snapshot.gitCommitEnabled).toBe(false);
        expect(snapshot.modelId).toBe("off");
        expect(getProjectEmbeddingSnapshot("git:corrupt")?.runtimeFingerprint).toBe(
            snapshot.runtimeFingerprint,
        );
    });

    it("invalidates stale embedding results when registration changes during an in-flight call", async () => {
        let release: (() => void) | undefined;
        _setTestProviderFactoryForProject(
            (config) =>
                new (class extends FakeEmbeddingProvider {
                    async embed(): Promise<Float32Array> {
                        await new Promise<void>((resolve) => {
                            release = resolve;
                        });
                        return new Float32Array([1, 2]);
                    }
                })(config.provider === "local" ? config.model : "off"),
        );

        registerProjectEmbedding(
            useTempDb(),
            "git:project",
            localConfig("model-a"),
            { memoryEnabled: true, gitCommitEnabled: false },
            "/tmp/project",
        );
        const inFlight = embedTextForProject("git:project", "hello");
        registerProjectEmbedding(
            openDatabase(),
            "git:project",
            localConfig("model-b"),
            { memoryEnabled: true, gitCommitEnabled: false },
            "/tmp/project",
        );

        release?.();

        expect(await inFlight).toBeNull();
    });

    it("defers proactive memory and history backfill during a stream but keeps query embedding available", async () => {
        _setTestProviderFactoryForProject(
            (config) =>
                new FakeEmbeddingProvider(config.provider === "local" ? config.model : "off"),
        );
        const db = useTempDb();
        const projectIdentity = "git:streaming-embedding-gate";
        insertMemory(db, {
            projectPath: projectIdentity,
            category: "CONSTRAINTS",
            content: "Embed after the stream.",
        });
        seedCompartmentWithFts(db, "ses-streaming-embedding-gate");
        registerProjectEmbedding(
            db,
            projectIdentity,
            localConfig("model-a"),
            { memoryEnabled: true, gitCommitEnabled: false },
            "/tmp/streaming-embedding-gate",
        );
        recordSessionProjectIdentity(db, "ses-streaming-embedding-gate", projectIdentity);
        setEmbeddingSessionBusy("ses-streaming-embedding-gate", true);
        try {
            expect(await embedUnembeddedMemoriesForProject(db, projectIdentity)).toBe(0);
            expect((await sweepAllRegisteredProjects(db)).chunksEmbedded).toBe(0);
            expect(
                (
                    await embedSessionCompartmentChunks(
                        db,
                        projectIdentity,
                        "ses-streaming-embedding-gate",
                    )
                ).status,
            ).toBe("aborted");
            expect(
                await embedTextForProject(
                    projectIdentity,
                    "search while streaming",
                    undefined,
                    "query",
                ),
            ).not.toBeNull();
        } finally {
            setEmbeddingSessionBusy("ses-streaming-embedding-gate", false);
        }
        expect(await embedUnembeddedMemoriesForProject(db, projectIdentity)).toBe(1);
        expect(
            (
                await embedSessionCompartmentChunks(
                    db,
                    projectIdentity,
                    "ses-streaming-embedding-gate",
                )
            ).embedded,
        ).toBe(1);
    });

    it("stores unembedded memory vectors when the memory content stays unchanged", async () => {
        _setTestProviderFactoryForProject(
            (config) =>
                new FakeEmbeddingProvider(config.provider === "local" ? config.model : "off"),
        );
        const db = useTempDb();
        const projectIdentity = "git:memory-backfill";
        const memory = insertMemory(db, {
            projectPath: projectIdentity,
            category: "CONSTRAINTS",
            content: "Backfill this exact memory.",
        });
        registerProjectEmbedding(
            db,
            projectIdentity,
            localConfig("model-a"),
            { memoryEnabled: true, gitCommitEnabled: false },
            "/tmp/memory-backfill",
        );

        const embedded = await embedUnembeddedMemoriesForProject(db, projectIdentity, 10);

        expect(embedded).toBe(1);
        expect(
            loadAllEmbeddings(db, projectIdentity, currentModelId(projectIdentity)).has(memory.id),
        ).toBe(true);
    });

    it("reports the same active and permanent memories that the embedder selects", async () => {
        _setTestProviderFactoryForProject(() => new FakeEmbeddingProvider("model-a"));
        const db = useTempDb();
        const projectIdentity = "git:memory-coverage";
        const [active, permanent, archived] = (["active", "permanent", "archived"] as const).map(
            (status) =>
                insertMemory(db, {
                    projectPath: projectIdentity,
                    category: "CONSTRAINTS",
                    content: `A distinct ${status} memory.`,
                }),
        );
        updateMemoryStatus(db, permanent.id, "permanent");
        updateMemoryStatus(db, archived.id, "archived");
        registerProjectEmbedding(
            db,
            projectIdentity,
            localConfig("model-a"),
            { memoryEnabled: true, gitCommitEnabled: false },
            "/tmp/memory-coverage",
        );
        const coverage = () =>
            getEmbeddingCoverageStatus(db, projectIdentity, "ses-coverage").memories;
        const before = coverage();
        const embedded = await embedUnembeddedMemoriesForProject(db, projectIdentity);

        expect(embedded).toBe(2);
        expect([
            ...loadAllEmbeddings(db, projectIdentity, currentModelId(projectIdentity)).keys(),
        ]).toEqual([active.id, permanent.id]);
        expect(before).toEqual({ embedded: 0, total: embedded });
        expect(coverage()).toEqual({ embedded, total: embedded });
    });

    it("skips stale sweep results when a memory changes before the batch save", async () => {
        let release: (() => void) | undefined;
        let batchStarted: (() => void) | undefined;
        _setTestProviderFactoryForProject(
            (config) =>
                new (class extends FakeEmbeddingProvider {
                    override async embedBatch(texts: string[]): Promise<Float32Array[]> {
                        batchStarted?.();
                        await new Promise<void>((resolve) => {
                            release = resolve;
                        });
                        return super.embedBatch(texts);
                    }
                })(config.provider === "local" ? config.model : "off"),
        );
        const db = useTempDb();
        const projectIdentity = "git:memory-stale";
        const memory = insertMemory(db, {
            projectPath: projectIdentity,
            category: "CONSTRAINTS",
            content: "Old memory body",
        });
        registerProjectEmbedding(
            db,
            projectIdentity,
            localConfig("model-a"),
            { memoryEnabled: true, gitCommitEnabled: false },
            "/tmp/memory-stale",
        );

        const started = new Promise<void>((resolve) => {
            batchStarted = resolve;
        });
        const inFlight = embedUnembeddedMemoriesForProject(db, projectIdentity, 10);
        await started;
        db.prepare(
            "UPDATE memories SET content = ?, normalized_hash = ?, updated_at = ? WHERE id = ?",
        ).run("New memory body", "new-memory-hash", Date.now(), memory.id);
        release?.();

        expect(await inFlight).toBe(0);
        expect(loadAllEmbeddings(db, projectIdentity, currentModelId(projectIdentity)).size).toBe(
            0,
        );
    });

    it("prunes expired synthetic-session ledger rows on project registration", () => {
        const db = useTempDb();
        const projectIdentity = "git:ledger-prune";
        const fifteenDaysMs = 15 * 24 * 60 * 60 * 1000;
        const thirteenDaysMs = 13 * 24 * 60 * 60 * 1000;
        // Both synthetic session keys the embedding lanes use: the primary lane
        // keys its ledger by the project identity, the shadow lane by
        // `shadow:<projectIdentity>`. Neither is ever session-deleted.
        for (const sessionId of [projectIdentity, `shadow:${projectIdentity}`]) {
            beginSynapseBatchLedger(db, {
                sessionId,
                projectPath: projectIdentity,
                scope: "memory",
                manifest: [],
                requestKey: `${sessionId}:old`,
            });
            beginSynapseBatchLedger(db, {
                sessionId,
                projectPath: projectIdentity,
                scope: "memory",
                manifest: [],
                requestKey: `${sessionId}:fresh`,
            });
            db.prepare(
                "UPDATE synapse_batch_ledger SET updated_at = ? WHERE session_id = ? AND request_key = ?",
            ).run(Date.now() - fifteenDaysMs, sessionId, `${sessionId}:old`);
            db.prepare(
                "UPDATE synapse_batch_ledger SET updated_at = ? WHERE session_id = ? AND request_key = ?",
            ).run(Date.now() - thirteenDaysMs, sessionId, `${sessionId}:fresh`);
        }

        registerProjectEmbedding(
            db,
            projectIdentity,
            localConfig("model-a"),
            { memoryEnabled: true, gitCommitEnabled: false },
            "/tmp/ledger-prune",
        );

        // Rows older than the 14-day TTL are gone from both synthetic sessions;
        // rows inside the TTL are kept.
        expect(
            countRows(
                db,
                "SELECT COUNT(*) AS count FROM synapse_batch_ledger WHERE request_key LIKE '%:old'",
            ),
        ).toBe(0);
        expect(
            countRows(
                db,
                "SELECT COUNT(*) AS count FROM synapse_batch_ledger WHERE request_key LIKE '%:fresh'",
            ),
        ).toBe(2);
    });

    it("keeps memory, commit, and chunk embeddings coexisting per model", async () => {
        const db = useTempDb();
        const projectIdentity = "git:coexist";
        const memory = insertMemory(db, {
            projectPath: projectIdentity,
            category: "CONSTRAINTS",
            content: "Keep per-model vectors independent.",
        });
        upsertCommits(db, projectIdentity, [makeGitCommit("coexist-a", 1000)]);
        const commitSha = makeGitCommit("coexist-a", 1000).sha;
        const compartmentId = seedCompartmentWithFts(db, "ses-coexist");
        const windows = chunkCanonicalText("[1] U: hello", 1, 1, 10_000);

        const first = registerProjectEmbedding(
            db,
            projectIdentity,
            localConfig("model-a"),
            { memoryEnabled: true, gitCommitEnabled: true },
            "/tmp/coexist",
        );
        saveEmbedding(db, memory.id, new Float32Array([1, 0]), first.modelId);
        saveCommitEmbedding(db, commitSha, new Float32Array([1, 0]), first.modelId);
        replaceCompartmentChunkEmbeddings(
            db,
            windows.map((window) => ({
                compartmentId,
                sessionId: "ses-coexist",
                projectPath: projectIdentity,
                window,
                modelId: first.chunkModelId,
                vector: new Float32Array([1, 0]),
            })),
        );

        const second = registerProjectEmbedding(
            db,
            projectIdentity,
            localConfig("model-b"),
            { memoryEnabled: true, gitCommitEnabled: true },
            "/tmp/coexist",
        );
        saveEmbedding(db, memory.id, new Float32Array([0, 1]), second.modelId);
        saveCommitEmbedding(db, commitSha, new Float32Array([0, 1]), second.modelId);
        replaceCompartmentChunkEmbeddings(
            db,
            windows.map((window) => ({
                compartmentId,
                sessionId: "ses-coexist",
                projectPath: projectIdentity,
                window,
                modelId: second.chunkModelId,
                vector: new Float32Array([0, 1]),
            })),
        );

        saveEmbedding(db, memory.id, new Float32Array([0, 2]), second.modelId);

        expect(
            Array.from(
                loadAllEmbeddings(db, projectIdentity, first.modelId).get(memory.id)!.embedding,
            ),
        ).toEqual([1, 0]);
        expect(
            Array.from(
                loadAllEmbeddings(db, projectIdentity, second.modelId).get(memory.id)!.embedding,
            ),
        ).toEqual([0, 2]);
        expect(
            countRows(
                db,
                `SELECT COUNT(*) AS count FROM git_commit_embeddings e
                 JOIN git_commits c ON c.sha = e.sha WHERE c.project_path = ?`,
                projectIdentity,
            ),
        ).toBe(2);
        expect(
            await loadCompartmentChunkEmbeddingsForSearch(
                db,
                "ses-coexist",
                projectIdentity,
                first.chunkModelId,
            ),
        ).toHaveLength(1);
        expect(
            await loadCompartmentChunkEmbeddingsForSearch(
                db,
                "ses-coexist",
                projectIdentity,
                second.chunkModelId,
            ),
        ).toHaveLength(1);

        const restored = registerProjectEmbedding(
            db,
            projectIdentity,
            localConfig("model-a"),
            { memoryEnabled: true, gitCommitEnabled: true },
            "/tmp/coexist",
        );
        expect(restored.modelId).toBe(first.modelId);
        expect(loadAllEmbeddings(db, projectIdentity, restored.modelId).has(memory.id)).toBe(true);
    });

    describe("embedding identity activity", () => {
        const DAY_MS = 24 * 60 * 60 * 1000;
        const now = Date.UTC(2026, 11, 26, 10);
        const features = { memoryEnabled: true, gitCommitEnabled: true };

        const register = (db: Database, project: string, model = "original") =>
            registerProjectEmbedding(db, project, localConfig(model), features, "/repo");
        const activity = (db: Database, project: string) =>
            db
                .prepare(
                    "SELECT last_active_at FROM embedding_identity_active WHERE project_path = ? ORDER BY scope",
                )
                .all(project)
                .map((row) => (row as { last_active_at: number }).last_active_at);

        it("refreshes a 13-day-old active identity and preserves its vectors after a switch", () => {
            const db = useTempDb();
            const project = "git:refresh-active";
            const clock = spyOn(Date, "now").mockReturnValue(now - 13 * DAY_MS);
            try {
                const original = register(db, project);
                const memory = insertMemory(db, {
                    projectPath: project,
                    category: "CONSTRAINTS",
                    content: "Keep the vectors for the model that has been in use.",
                });
                saveEmbedding(db, memory.id, Float32Array.of(1, 0), original.modelId);

                clock.mockReturnValue(now);
                expect(register(db, project).generation).toBe(original.generation);
                expect(activity(db, project)).toEqual([now, now, now]);

                const switchedAt = now + 2 * DAY_MS;
                clock.mockReturnValue(switchedAt);
                register(db, project, "fallback");
                expect(sweepStaleEmbeddingIdentitiesForProject(db, project, switchedAt)).toEqual({
                    memoryRowsDeleted: 0,
                    commitRowsDeleted: 0,
                    chunkRowsDeleted: 0,
                    trackingRowsDeleted: 0,
                });
                expect(loadAllEmbeddings(db, project, original.modelId).has(memory.id)).toBe(true);
            } finally {
                clock.mockRestore();
            }
        });

        it("registers the same identity later that day without a write", () => {
            const db = useTempDb();
            const project = "git:refresh-read-only";
            const clock = spyOn(Date, "now").mockReturnValue(now);
            try {
                register(db, project);
                const totalChanges = db.prepare("SELECT total_changes() AS count");
                const before = totalChanges.get();
                const exec = spyOn(db, "exec");
                try {
                    clock.mockReturnValue(now + DAY_MS / 2);
                    register(db, project);
                    expect(activity(db, project)).toEqual([now, now, now]);
                    expect(totalChanges.get()).toEqual(before);
                    expect(exec.mock.calls).toEqual([]);
                } finally {
                    exec.mockRestore();
                }
            } finally {
                clock.mockRestore();
            }
        });

        it("defers a due identity refresh on a busy database without stopping registration", () => {
            const db = useTempDb();
            const project = "git:refresh-busy";
            const originalActivity = now - 2 * DAY_MS;
            const clock = spyOn(Date, "now").mockReturnValue(originalActivity);
            const locker = new Database(getDatabasePath(db)!);
            try {
                const original = register(db, project);
                clock.mockReturnValue(now);
                const timeout = db.prepare("PRAGMA busy_timeout").get();
                locker.exec("BEGIN IMMEDIATE");
                const exec = spyOn(db, "exec");
                try {
                    expect(register(db, project).generation).toBe(original.generation);
                    expect(activity(db, project)).toEqual(Array(3).fill(originalActivity));
                    expect(exec).toHaveBeenCalledWith("PRAGMA busy_timeout=25");
                    expect(db.prepare("PRAGMA busy_timeout").get()).toEqual(timeout);
                } finally {
                    exec.mockRestore();
                    locker.exec("ROLLBACK");
                }
                register(db, project);
                expect(activity(db, project)).toEqual([now, now, now]);
            } finally {
                locker.close();
                clock.mockRestore();
            }
        });
    });

    it("garbage-collects only stale inactive embedding identities after the grace window", async () => {
        const db = useTempDb();
        const projectIdentity = "git:gc";
        const memory = insertMemory(db, {
            projectPath: projectIdentity,
            category: "CONSTRAINTS",
            content: "Delete only stale inactive embedding vectors.",
        });
        upsertCommits(db, projectIdentity, [makeGitCommit("gc-a", 1000)]);
        const commitSha = makeGitCommit("gc-a", 1000).sha;
        const compartmentId = seedCompartmentWithFts(db, "ses-gc");
        const windows = chunkCanonicalText("[1] U: hello", 1, 1, 10_000);
        const now = Date.now();

        const first = registerProjectEmbedding(
            db,
            projectIdentity,
            localConfig("model-a"),
            { memoryEnabled: true, gitCommitEnabled: true },
            "/tmp/gc",
        );
        saveEmbedding(db, memory.id, new Float32Array([1, 0]), first.modelId);
        saveCommitEmbedding(db, commitSha, new Float32Array([1, 0]), first.modelId);
        replaceCompartmentChunkEmbeddings(
            db,
            windows.map((window) => ({
                compartmentId,
                sessionId: "ses-gc",
                projectPath: projectIdentity,
                window,
                modelId: first.chunkModelId,
                vector: new Float32Array([1, 0]),
            })),
        );

        const second = registerProjectEmbedding(
            db,
            projectIdentity,
            localConfig("model-b"),
            { memoryEnabled: true, gitCommitEnabled: true },
            "/tmp/gc",
        );
        saveEmbedding(db, memory.id, new Float32Array([0, 1]), second.modelId);
        saveCommitEmbedding(db, commitSha, new Float32Array([0, 1]), second.modelId);
        replaceCompartmentChunkEmbeddings(
            db,
            windows.map((window) => ({
                compartmentId,
                sessionId: "ses-gc",
                projectPath: projectIdentity,
                window,
                modelId: second.chunkModelId,
                vector: new Float32Array([0, 1]),
            })),
        );

        db.prepare(
            "UPDATE embedding_identity_active SET last_active_at = ? WHERE project_path = ? AND model_id IN (?, ?)",
        ).run(now - 15 * 24 * 60 * 60 * 1000, projectIdentity, first.modelId, first.chunkModelId);
        db.prepare(
            "UPDATE embedding_identity_active SET last_active_at = ? WHERE project_path = ? AND model_id IN (?, ?)",
        ).run(now - 15 * 24 * 60 * 60 * 1000, projectIdentity, second.modelId, second.chunkModelId);

        const swept = sweepStaleEmbeddingIdentitiesForProject(db, projectIdentity, now);

        expect(swept.memoryRowsDeleted).toBe(1);
        expect(swept.commitRowsDeleted).toBe(1);
        expect(swept.chunkRowsDeleted).toBe(1);
        expect(loadAllEmbeddings(db, projectIdentity, first.modelId).size).toBe(0);
        expect(loadAllEmbeddings(db, projectIdentity, second.modelId).size).toBe(1);
        expect(countEmbeddedCommits(db, projectIdentity, second.modelId)).toBe(1);
        expect(
            await loadCompartmentChunkEmbeddingsForSearch(
                db,
                "ses-gc",
                projectIdentity,
                second.chunkModelId,
            ),
        ).toHaveLength(1);

        saveEmbedding(db, memory.id, new Float32Array([1, 0]), first.modelId);
        db.prepare(
            `INSERT INTO embedding_identity_active (project_path, scope, model_id, last_active_at)
             VALUES (?, 'memory', ?, ?)`,
        ).run(projectIdentity, first.modelId, now - 13 * 24 * 60 * 60 * 1000);
        const withinGrace = sweepStaleEmbeddingIdentitiesForProject(db, projectIdentity, now);
        expect(withinGrace.memoryRowsDeleted).toBe(0);
        expect(loadAllEmbeddings(db, projectIdentity, first.modelId).size).toBe(1);
    });

    it("discovers legacy models before admission and records at most 25 per scope per registration", () => {
        const db = useTempDb();
        const project = "git:legacy-bounded";
        const memory = insertMemory(db, {
            projectPath: project,
            category: "CONSTRAINTS",
            content: "Legacy vectors",
        });
        for (let i = 0; i < 60; i++)
            saveEmbedding(db, memory.id, new Float32Array([1, 0]), `legacy-${i}`);
        const prepare = db.prepare.bind(db);
        const discoveryInTransaction: boolean[] = [];
        const spy = spyOn(db, "prepare").mockImplementation((sql: string) => {
            if (sql.includes("SELECT model_id FROM")) discoveryInTransaction.push(db.inTransaction);
            return prepare(sql);
        });
        try {
            const register = () =>
                registerProjectEmbedding(
                    db,
                    project,
                    localConfig("current"),
                    { memoryEnabled: true, gitCommitEnabled: false },
                    "/tmp/legacy",
                );
            const count = () =>
                (
                    db
                        .prepare(
                            "SELECT COUNT(*) AS n FROM embedding_identity_active WHERE project_path=? AND model_id LIKE 'legacy-%'",
                        )
                        .get(project) as { n: number }
                ).n;
            register();
            expect(count()).toBe(25);
            register();
            expect(count()).toBe(50);
            register();
            expect(count()).toBe(60);
            expect(discoveryInTransaction.length).toBeGreaterThan(0);
            expect(discoveryInTransaction.every((inside) => !inside)).toBe(true);
        } finally {
            spy.mockRestore();
        }
    });

    // Registration runs on every OpenCode auto-embed claim and on every
    // maintenance tick (ensureProjectRegisteredFromOpenCodeDirectory is not
    // cached). Once every legacy model has a marker and no chunk is mis-scoped,
    // re-registration should cost a few indexed lookups. The legacy-model query
    // is a DISTINCT over every memory, commit and chunk vector of the project,
    // measured at 107-234 ms on a real store, and it runs synchronously on the
    // host's event loop even though it no longer holds the writer lock.
    it("does not rescan the project's vector tables for legacy models on a steady-state re-registration", () => {
        const db = useTempDb();
        const project = "git:steady-state";
        const memory = insertMemory(db, {
            projectPath: project,
            category: "CONSTRAINTS",
            content: "Steady state",
        });
        for (let i = 0; i < 3; i++)
            saveEmbedding(db, memory.id, new Float32Array([1, 0]), `legacy-${i}`);
        const prepare = db.prepare.bind(db);
        let counting = false;
        let legacyScans = 0;
        const spy = spyOn(db, "prepare").mockImplementation((sql: string) => {
            const statement = prepare(sql);
            if (!sql.includes("SELECT DISTINCT e.model_id")) return statement;
            for (const method of ["all", "run", "get", "iterate"] as const) {
                const original = (statement as unknown as Record<string, unknown>)[method];
                if (typeof original !== "function") continue;
                Object.defineProperty(statement, method, {
                    configurable: true,
                    value: (...args: unknown[]) => {
                        if (counting) legacyScans++;
                        return (original as (...a: unknown[]) => unknown).apply(statement, args);
                    },
                });
            }
            return statement;
        });
        try {
            const register = () =>
                registerProjectEmbedding(
                    db,
                    project,
                    localConfig("current"),
                    { memoryEnabled: true, gitCommitEnabled: true },
                    "/tmp/steady-state",
                );
            register();
            counting = true;
            register();
            expect(legacyScans).toBe(0);
        } finally {
            spy.mockRestore();
        }
    });

    it("deletes stale embedding rows in bounded batches and resumes on the next sweep", () => {
        const db = useTempDb();
        const projectIdentity = "git:gc-batched";
        const compartmentId = seedCompartmentWithFts(db, "ses-gc-batched");
        const windows = chunkCanonicalText("[1] U: hello", 1, 1, 10_000);
        const now = Date.now();
        const first = registerProjectEmbedding(
            db,
            projectIdentity,
            localConfig("model-a"),
            { memoryEnabled: true, gitCommitEnabled: false },
            "/tmp/gc-batched",
        );
        replaceCompartmentChunkEmbeddings(
            db,
            windows.map((window) => ({
                compartmentId,
                sessionId: "ses-gc-batched",
                projectPath: projectIdentity,
                window,
                modelId: first.chunkModelId,
                vector: new Float32Array([1, 0]),
            })),
        );
        db.prepare(
            `WITH RECURSIVE seq(n) AS (
                 SELECT 1
                 UNION ALL
                 SELECT n + 1 FROM seq WHERE n < 299
             )
             INSERT INTO compartment_chunk_embeddings(
                 compartment_id, session_id, project_path, harness, window_index,
                 start_ordinal, end_ordinal, chunk_hash, model_id, dims, vector, created_at
             )
             SELECT base.compartment_id, base.session_id, base.project_path, base.harness, seq.n,
                    base.start_ordinal, base.end_ordinal, base.chunk_hash || '-' || seq.n,
                    base.model_id, base.dims, base.vector, base.created_at
             FROM compartment_chunk_embeddings base
             CROSS JOIN seq
             WHERE base.compartment_id = ? AND base.model_id = ? AND base.window_index = 0`,
        ).run(compartmentId, first.chunkModelId);

        registerProjectEmbedding(
            db,
            projectIdentity,
            localConfig("model-b"),
            { memoryEnabled: true, gitCommitEnabled: false },
            "/tmp/gc-batched",
        );
        db.prepare(
            `UPDATE embedding_identity_active
             SET last_active_at = ?
             WHERE project_path = ? AND scope = 'chunk' AND model_id = ?`,
        ).run(now - 15 * 24 * 60 * 60 * 1000, projectIdentity, first.chunkModelId);

        const firstSweep = sweepStaleEmbeddingIdentitiesForProject(db, projectIdentity, now);
        expect(firstSweep.chunkRowsDeleted).toBe(25);
        expect(firstSweep.trackingRowsDeleted).toBe(0);
        expect(
            db
                .prepare(
                    "SELECT COUNT(*) AS count FROM compartment_chunk_embeddings WHERE project_path = ? AND model_id = ?",
                )
                .get(projectIdentity, first.chunkModelId),
        ).toEqual({ count: 275 });

        const secondSweep = sweepStaleEmbeddingIdentitiesForProject(db, projectIdentity, now);
        expect(secondSweep.chunkRowsDeleted).toBe(25);
        expect(secondSweep.trackingRowsDeleted).toBe(0);
        for (let batch = 0; batch < 9; batch++) {
            expect(
                sweepStaleEmbeddingIdentitiesForProject(db, projectIdentity, now).chunkRowsDeleted,
            ).toBe(25);
        }
        const finalSweep = sweepStaleEmbeddingIdentitiesForProject(db, projectIdentity, now);
        expect(finalSweep.chunkRowsDeleted).toBe(25);
        expect(finalSweep.trackingRowsDeleted).toBe(1);
    });

    it("drains many stale GC batches within one maintenance tick", async () => {
        const db = useTempDb();
        const project = "git:gc-tick-drain";
        registerProjectEmbedding(
            db,
            project,
            localConfig("current"),
            { memoryEnabled: true, gitCommitEnabled: false },
            "/tmp/gc-tick",
        );
        for (let i = 0; i < 100; i++)
            db.prepare("INSERT INTO embedding_identity_active VALUES (?, 'memory', ?, 0)").run(
                project,
                `expired-${i}`,
            );
        expect(
            (await drainStaleEmbeddingIdentitiesForProject(db, project)).trackingRowsDeleted,
        ).toBe(100);
    });

    it("bounds stale GC even when expired identities have no vectors", () => {
        const db = useTempDb();
        const project = "git:empty-gc-bounded";
        registerProjectEmbedding(
            db,
            project,
            localConfig("current"),
            { memoryEnabled: true, gitCommitEnabled: false },
            "/tmp/empty-gc",
        );
        for (let i = 0; i < 60; i++)
            db.prepare("INSERT INTO embedding_identity_active VALUES (?, 'memory', ?, 0)").run(
                project,
                `expired-${i}`,
            );
        expect(sweepStaleEmbeddingIdentitiesForProject(db, project).trackingRowsDeleted).toBe(25);
        expect(sweepStaleEmbeddingIdentitiesForProject(db, project).trackingRowsDeleted).toBe(25);
        expect(sweepStaleEmbeddingIdentitiesForProject(db, project).trackingRowsDeleted).toBe(10);
    });

    it("suppresses GC while a project's last config load was untrusted", () => {
        const db = useTempDb();
        const projectIdentity = "git:untrusted-gc";
        const memory = insertMemory(db, {
            projectPath: projectIdentity,
            category: "CONSTRAINTS",
            content: "Do not GC off a degraded config load.",
        });
        const now = Date.now();

        const first = registerProjectEmbedding(
            db,
            projectIdentity,
            localConfig("model-a"),
            { memoryEnabled: true, gitCommitEnabled: false },
            "/tmp/untrusted-gc",
        );
        saveEmbedding(db, memory.id, new Float32Array([1, 0]), first.modelId);

        const second = registerProjectEmbedding(
            db,
            projectIdentity,
            localConfig("model-b"),
            { memoryEnabled: true, gitCommitEnabled: false },
            "/tmp/untrusted-gc",
        );
        saveEmbedding(db, memory.id, new Float32Array([0, 1]), second.modelId);
        // Age model-a past the grace window so it is a genuine GC candidate.
        db.prepare(
            "UPDATE embedding_identity_active SET last_active_at = ? WHERE project_path = ? AND model_id = ?",
        ).run(now - 15 * 24 * 60 * 60 * 1000, projectIdentity, first.modelId);

        // A subsequent untrusted config load latches the project: GC must no-op
        // even though model-a is a valid stale candidate, because the snapshot it
        // would delete against is last-known-good rather than a trusted config.
        markProjectLoadUntrusted(projectIdentity);
        const suppressed = sweepStaleEmbeddingIdentitiesForProject(db, projectIdentity, now);
        expect(suppressed.memoryRowsDeleted).toBe(0);
        expect(loadAllEmbeddings(db, projectIdentity, first.modelId).size).toBe(1);

        // A trusted re-register clears the latch; GC resumes and reaps model-a.
        const third = registerProjectEmbedding(
            db,
            projectIdentity,
            localConfig("model-b"),
            { memoryEnabled: true, gitCommitEnabled: false },
            "/tmp/untrusted-gc",
        );
        expect(third.modelId).toBe(second.modelId);
        db.prepare(
            "UPDATE embedding_identity_active SET last_active_at = ? WHERE project_path = ? AND model_id = ?",
        ).run(now - 15 * 24 * 60 * 60 * 1000, projectIdentity, first.modelId);
        const resumed = sweepStaleEmbeddingIdentitiesForProject(db, projectIdentity, now);
        expect(resumed.memoryRowsDeleted).toBe(1);
        expect(loadAllEmbeddings(db, projectIdentity, first.modelId).size).toBe(0);
        expect(loadAllEmbeddings(db, projectIdentity, second.modelId).size).toBe(1);
    });

    it("keeps old-model compartment chunk embeddings inert on provider change", async () => {
        const db = useTempDb();
        const compartmentId = seedCompartmentWithFts(db, "ses-wipe");
        const windows = chunkCanonicalText("[1] U: hello", 1, 1, 10_000);
        replaceCompartmentChunkEmbeddings(
            db,
            windows.map((window) => ({
                compartmentId,
                sessionId: "ses-wipe",
                projectPath: "git:wipe",
                window,
                modelId: "stale:model",
                vector: new Float32Array([1, 0]),
            })),
        );

        registerProjectEmbedding(
            db,
            "git:wipe",
            localConfig("model-b"),
            { memoryEnabled: true, gitCommitEnabled: false },
            "/tmp/wipe",
        );

        expect(
            await loadCompartmentChunkEmbeddingsForSearch(
                db,
                "ses-wipe",
                "git:wipe",
                currentChunkModelId("git:wipe"),
            ),
        ).toHaveLength(0);
        expect(
            await loadCompartmentChunkEmbeddingsForSearch(
                db,
                "ses-wipe",
                "git:wipe",
                "stale:model",
            ),
        ).toHaveLength(1);
    });

    it("backfill drains missing compartment chunks and is idempotent", async () => {
        let batchCalls = 0;
        _setTestProviderFactoryForProject(
            (config) =>
                new (class extends FakeEmbeddingProvider {
                    override async embedBatch(texts: string[]): Promise<Float32Array[]> {
                        batchCalls += 1;
                        return super.embedBatch(texts);
                    }
                })(config.provider === "local" ? config.model : "off"),
        );
        const db = useTempDb();
        seedCompartmentWithFts(db, "ses-backfill");
        recordSessionProjectIdentity(db, "ses-backfill", "git:backfill");
        registerProjectEmbedding(
            db,
            "git:backfill",
            localConfig("model-a"),
            { memoryEnabled: true, gitCommitEnabled: false },
            "/tmp/backfill",
        );

        const first = await sweepAllRegisteredProjects(db, 5);
        expect(first.chunksEmbedded).toBe(1);
        expect(
            await loadCompartmentChunkEmbeddingsForSearch(
                db,
                "ses-backfill",
                "git:backfill",
                currentChunkModelId("git:backfill"),
            ),
        ).toHaveLength(1);

        const second = await sweepAllRegisteredProjects(db, 5);
        expect(second.chunksEmbedded).toBe(0);
        expect(batchCalls).toBe(1);
    });

    it("caps each automatic chunk-drain tick and yields before provider work", async () => {
        let candidateYields = 0;
        const providerAfterYields: number[] = [];
        _setTestProviderFactoryForProject(
            (config) =>
                new (class extends FakeEmbeddingProvider {
                    override async embedBatch(texts: string[]): Promise<Float32Array[]> {
                        providerAfterYields.push(candidateYields);
                        return super.embedBatch(texts);
                    }
                })(config.provider === "local" ? config.model : "off"),
        );
        const db = useTempDb();
        seedManyCompartmentsWithFts(db, "ses-tick-cap", 9);
        recordSessionProjectIdentity(db, "ses-tick-cap", "git:tick-cap");
        registerProjectEmbedding(
            db,
            "git:tick-cap",
            localConfig("model-a"),
            { memoryEnabled: true, gitCommitEnabled: false },
            "/tmp/tick-cap",
        );
        const date = spyOn(Date, "now").mockReturnValue(Date.now());
        const monotonic = spyOn(performance, "now").mockReturnValue(0);
        const schedule = setTimeout;
        const timer = spyOn(globalThis, "setTimeout").mockImplementation(((fn, delay, ...args) =>
            delay === 0
                ? schedule(() => {
                      candidateYields++;
                      fn(...args);
                  }, delay)
                : schedule(fn, delay, ...args)) as typeof setTimeout);
        try {
            expect(await embedUnembeddedCompartmentChunksForProject(db, "git:tick-cap")).toBe(8);
            expect(providerAfterYields.length).toBeGreaterThan(1);
            expect(new Set(providerAfterYields)).toEqual(new Set([8]));
            providerAfterYields.length = 0;
            expect(await embedUnembeddedCompartmentChunksForProject(db, "git:tick-cap")).toBe(1);
            expect(new Set(providerAfterYields)).toEqual(new Set([9]));
        } finally {
            timer.mockRestore();
            monotonic.mockRestore();
            date.mockRestore();
        }
    });

    it("bounds provider call size even when one compartment has many windows (#207)", async () => {
        const callSizes: number[] = [];
        _setTestProviderFactoryForProject(
            (config) =>
                new (class extends FakeEmbeddingProvider {
                    override async embedBatch(texts: string[]): Promise<Float32Array[]> {
                        callSizes.push(texts.length);
                        return super.embedBatch(texts);
                    }
                })(config.provider === "local" ? config.model : "off"),
        );
        const db = useTempDb();
        const compartmentId = seedOversizedCompartmentWithFts(db, "ses-huge");
        recordSessionProjectIdentity(db, "ses-huge", "git:huge");
        registerProjectEmbedding(
            db,
            "git:huge",
            localConfig("model-a"),
            { memoryEnabled: true, gitCommitEnabled: false },
            "/tmp/huge",
        );

        const embedded = await embedUnembeddedCompartmentChunksForProject(db, "git:huge");
        expect(embedded).toBe(1);

        // The single compartment produced many windows; assert NO provider call
        // exceeded the per-call window cap (MAX_WINDOWS_PER_EMBED_CALL = 2), i.e.
        // the windows were sub-batched across calls rather than sent as one
        // enormous payload.
        expect(callSizes.length).toBeGreaterThan(1);
        for (const size of callSizes) {
            expect(size).toBeLessThanOrEqual(2);
        }

        // And the compartment is fully embedded (one row per window, all persisted).
        const rows = await loadCompartmentChunkEmbeddingsForSearch(
            db,
            "ses-huge",
            "git:huge",
            currentChunkModelId("git:huge"),
        );
        expect(rows.length).toBeGreaterThan(1);
        expect(new Set(rows.map((r) => r.compartmentId))).toEqual(new Set([compartmentId]));
    });

    it("keeps passive chunk backfill scoped to the caller project", async () => {
        _setTestProviderFactoryForProject(
            (config) =>
                new FakeEmbeddingProvider(config.provider === "local" ? config.model : "off"),
        );
        const db = useTempDb();
        seedCompartmentWithFts(db, "ses-project-a");
        seedCompartmentWithFts(db, "ses-project-b");
        recordSessionProjectIdentity(db, "ses-project-a", "git:project-a");
        recordSessionProjectIdentity(db, "ses-project-b", "git:project-b");
        registerProjectEmbedding(
            db,
            "git:project-a",
            localConfig("model-a"),
            { memoryEnabled: true, gitCommitEnabled: false },
            "/tmp/project-a",
        );

        const embedded = await embedUnembeddedCompartmentChunksForProject(db, "git:project-a");

        expect(embedded).toBe(1);
        expect(
            await loadCompartmentChunkEmbeddingsForSearch(
                db,
                "ses-project-a",
                "git:project-a",
                currentChunkModelId("git:project-a"),
            ),
        ).toHaveLength(1);
        expect(
            await loadCompartmentChunkEmbeddingsForSearch(
                db,
                "ses-project-b",
                "git:project-a",
                currentChunkModelId("git:project-a"),
            ),
        ).toHaveLength(0);
        expect(
            await loadCompartmentChunkEmbeddingsForSearch(
                db,
                "ses-project-b",
                "git:project-b",
                currentChunkModelId("git:project-a"),
            ),
        ).toHaveLength(0);
    });

    function countRepairScans(db: Database, canReadRevision?: () => boolean) {
        const prepare = db.prepare.bind(db);
        const scans: unknown[] = [];
        const spy = spyOn(db, "prepare").mockImplementation((sql: string) => {
            const statement = prepare(sql);
            if (canReadRevision && sql.includes("FROM pragma_data_version")) {
                const get = statement.get.bind(statement);
                Object.defineProperty(statement, "get", {
                    configurable: true,
                    value: (...args: unknown[]) => (canReadRevision() ? get(...args) : undefined),
                });
            }
            if (
                sql.startsWith("SELECT id FROM (") &&
                sql.includes(MIS_SCOPED_PROJECT_CHUNK_IDS_SQL)
            ) {
                const all = statement.all.bind(statement);
                Object.defineProperty(statement, "all", {
                    configurable: true,
                    value: (...args: unknown[]) => {
                        scans.push(args[0]);
                        return all(...args);
                    },
                });
            }
            return statement;
        });
        return { scans, restore: () => spy.mockRestore() };
    }

    const REPAIR_PROJECT = "git:repair-memo";
    const REPAIR_SESSION = "ses-repair-memo";
    const REPAIR_INTERVAL_MS = 15 * 60 * 1000;

    function registerForRepair(db: Database, project = REPAIR_PROJECT) {
        return registerProjectEmbedding(
            db,
            project,
            localConfig("test-model"),
            { memoryEnabled: true, gitCommitEnabled: false },
            "/fixture/repair-memo",
        );
    }

    function repairClock() {
        let now = 0;
        _setChunkScopeRepairNowForTests(() => now);
        return (ms: number) => {
            now += ms;
        };
    }

    function seedRepairChunk(db: Database, compartmentId: number, project: string) {
        replaceCompartmentChunkEmbeddings(db, [
            {
                compartmentId,
                sessionId: REPAIR_SESSION,
                projectPath: project,
                modelId: currentChunkModelId(REPAIR_PROJECT),
                vector: new Float32Array([1, 0]),
                window: chunkCanonicalText("m[1] U: original", 1, 1, 512)[0],
            },
        ]);
    }

    it("defers chunk insert invalidation until 15 minutes after the last completed scan", () => {
        const db = useTempDb()!;
        const advance = repairClock();
        const compartmentId = seedCompartmentWithFts(db, REPAIR_SESSION);
        recordSessionProjectIdentity(db, REPAIR_SESSION, REPAIR_PROJECT);
        const { scans, restore } = countRepairScans(db);
        try {
            for (let i = 0; i < 1_000; i++) {
                seedRepairChunk(db, compartmentId, REPAIR_PROJECT);
                registerForRepair(db);
            }
            expect(scans).toHaveLength(1);
            advance(REPAIR_INTERVAL_MS - 1);
            registerForRepair(db);
            expect(scans).toHaveLength(1);
            advance(1);
            registerForRepair(db);
            expect(scans).toHaveLength(2);
            advance(REPAIR_INTERVAL_MS);
            registerForRepair(db);
            expect(scans).toHaveLength(2);
        } finally {
            restore();
        }
    });

    it("rescans immediately on session rebinding but not on unrelated local writes", () => {
        const db = useTempDb()!;
        repairClock();
        const compartmentId = seedCompartmentWithFts(db, REPAIR_SESSION);
        recordSessionProjectIdentity(db, REPAIR_SESSION, REPAIR_PROJECT);
        seedRepairChunk(db, compartmentId, REPAIR_PROJECT);
        const { scans, restore } = countRepairScans(db);
        try {
            registerForRepair(db);
            for (let poll = 0; poll < 5; poll++) {
                db.prepare(
                    "INSERT OR REPLACE INTO schema_migrations_meta(key, value) VALUES ('unrelated', ?)",
                ).run(String(poll));
                recordSessionProjectIdentity(db, REPAIR_SESSION, REPAIR_PROJECT);
                registerForRepair(db);
            }
            expect(scans).toHaveLength(1);
            db.prepare(
                "UPDATE session_projects SET project_path = 'git:rebound' WHERE session_id = ?",
            ).run(REPAIR_SESSION);
            registerForRepair(db);
            expect(scans).toHaveLength(2);
            expect(hasMisScopedCompartmentChunkEmbeddingsForProject(db, REPAIR_PROJECT)).toBe(
                false,
            );
        } finally {
            restore();
        }
    });

    it("waits for the next interval after a new session, and scans at once for a moved one", () => {
        const db = useTempDb()!;
        const advance = repairClock();
        const compartmentId = seedCompartmentWithFts(db, REPAIR_SESSION);
        registerForRepair(db);
        // No project is recorded for this session yet, so its chunks wait.
        seedRepairChunk(db, compartmentId, REPAIR_PROJECT);
        registerForRepair(db);
        const { scans, restore } = countRepairScans(db);
        const misfiled = () => hasMisScopedCompartmentChunkEmbeddingsForProject(db, REPAIR_PROJECT);
        try {
            for (let session = 0; session < 5; session++) {
                recordSessionProjectIdentity(db, `ses-new-${session}`, REPAIR_PROJECT);
                registerForRepair(db);
            }
            db.prepare(
                `INSERT INTO session_projects(session_id, harness, project_path, updated_at)
                 SELECT session_id, harness, 'git:rebound', 1
                 FROM compartment_chunk_embeddings LIMIT 1`,
            ).run();
            registerForRepair(db);
            expect(scans).toHaveLength(0);
            expect(misfiled()).toBe(true);
            advance(REPAIR_INTERVAL_MS);
            registerForRepair(db);
            expect(scans).toHaveLength(1);
            expect(misfiled()).toBe(false);
            registerForRepair(db);
            recordSessionProjectIdentity(db, "ses-new-0", "git:rebound");
            const before = scans.length;
            registerForRepair(db);
            expect(scans).toHaveLength(before + 1);
        } finally {
            restore();
        }
    });

    it("repairs a late chunk insert stamped with the old project without waiting for the deadline", () => {
        const db = useTempDb()!;
        repairClock();
        const compartmentId = seedCompartmentWithFts(db, REPAIR_SESSION);
        recordSessionProjectIdentity(db, REPAIR_SESSION, REPAIR_PROJECT);
        const newProject = "git:rebound";
        recordSessionProjectIdentity(db, REPAIR_SESSION, newProject);
        const { scans, restore } = countRepairScans(db);
        try {
            registerForRepair(db, newProject);
            expect(scans).toHaveLength(1);
            seedRepairChunk(db, compartmentId, REPAIR_PROJECT);
            expect(hasMisScopedCompartmentChunkEmbeddingsForProject(db, newProject)).toBe(true);
            registerForRepair(db, newProject);
            expect(scans).toHaveLength(2);
            expect(hasMisScopedCompartmentChunkEmbeddingsForProject(db, newProject)).toBe(false);
        } finally {
            restore();
        }
    });

    it("rescans immediately after the chunk writer rebinds a session on its own connection", async () => {
        const db = useTempDb()!;
        repairClock();
        const compartmentId = seedCompartmentWithFts(db, REPAIR_SESSION);
        recordSessionProjectIdentity(db, REPAIR_SESSION, REPAIR_PROJECT);
        seedRepairChunk(db, compartmentId, REPAIR_PROJECT);
        db.prepare(`WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM seq WHERE n < 100)
            INSERT INTO compartment_chunk_embeddings (
                compartment_id, session_id, project_path, harness, window_index, start_ordinal,
                end_ordinal, chunk_hash, model_id, dims, vector, created_at
            ) SELECT compartment_id, session_id, project_path, harness, seq.n, start_ordinal,
                end_ordinal, chunk_hash, model_id, dims, vector, created_at
            FROM compartment_chunk_embeddings CROSS JOIN seq WHERE compartment_id = ?`).run(
            compartmentId,
        );
        const { scans, restore } = countRepairScans(db);
        const writer = createChunkEmbeddingWriter(db)!;
        try {
            registerForRepair(db);
            expect(scans).toHaveLength(1);
            await writer.project("git:rebound", REPAIR_SESSION);
            // The writer's per-session repair moves only the first hundred chunks.
            expect(hasMisScopedCompartmentChunkEmbeddingsForProject(db, REPAIR_PROJECT)).toBe(true);
            registerForRepair(db);
            expect(scans).toHaveLength(2);
            expect(hasMisScopedCompartmentChunkEmbeddingsForProject(db, REPAIR_PROJECT)).toBe(
                false,
            );
        } finally {
            restore();
            await writer.close();
        }
    });

    for (const registers of [false, true]) {
        it(`rechecks a second connection's rebind ${registers ? "immediately once it has registered" : "at the deadline without triggers"}`, () => {
            const db = useTempDb()!;
            const advance = repairClock();
            const compartmentId = seedCompartmentWithFts(db, REPAIR_SESSION);
            recordSessionProjectIdentity(db, REPAIR_SESSION, REPAIR_PROJECT);
            seedRepairChunk(db, compartmentId, REPAIR_PROJECT);
            const other = new Database(getDatabasePath(db)!);
            const { scans, restore } = countRepairScans(db);
            const isMisScoped = () =>
                hasMisScopedCompartmentChunkEmbeddingsForProject(db, REPAIR_PROJECT);
            try {
                registerForRepair(db);
                expect(scans).toHaveLength(1);
                if (registers) registerForRepair(other, "git:other-process-project");
                other
                    .prepare(
                        "UPDATE session_projects SET project_path = 'git:rebound' WHERE session_id = ?",
                    )
                    .run(REPAIR_SESSION);
                expect(isMisScoped()).toBe(true);
                registerForRepair(db);
                if (!registers) {
                    expect(scans).toHaveLength(1);
                    expect(isMisScoped()).toBe(true);
                    advance(REPAIR_INTERVAL_MS - 1);
                    registerForRepair(db);
                    expect(scans).toHaveLength(1);
                    expect(isMisScoped()).toBe(true);
                    advance(1);
                    registerForRepair(db);
                }
                expect(scans).toHaveLength(2);
                expect(isMisScoped()).toBe(false);
            } finally {
                restore();
                other.close();
            }
        });
    }

    it("repairs an immediately mis-scoped chunk update and scans again after a nonempty result", () => {
        const db = useTempDb()!;
        repairClock();
        const compartmentId = seedCompartmentWithFts(db, REPAIR_SESSION);
        recordSessionProjectIdentity(db, REPAIR_SESSION, REPAIR_PROJECT);
        seedRepairChunk(db, compartmentId, REPAIR_PROJECT);
        const { scans, restore } = countRepairScans(db);
        try {
            registerForRepair(db);
            db.prepare("UPDATE compartment_chunk_embeddings SET project_path = ?").run("git:wrong");
            registerForRepair(db);
            expect(scans).toHaveLength(2);
            expect(hasMisScopedCompartmentChunkEmbeddingsForProject(db, REPAIR_PROJECT)).toBe(
                false,
            );
            registerForRepair(db);
            expect(scans).toHaveLength(3);
            registerForRepair(db);
            expect(scans).toHaveLength(3);
        } finally {
            restore();
        }
    });

    it("rescans immediately when an existing chunk's session first gets a binding", () => {
        const db = useTempDb()!;
        repairClock();
        const compartmentId = seedCompartmentWithFts(db, REPAIR_SESSION);
        seedRepairChunk(db, compartmentId, "git:wrong");
        // Recording the project repairs the session's first 100 chunks itself.
        db.exec(`WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 100)
            INSERT INTO compartment_chunk_embeddings(compartment_id, session_id, harness,
                project_path, window_index, start_ordinal, end_ordinal, chunk_hash, model_id,
                dims, vector, created_at)
            SELECT compartment_id, session_id, harness, project_path, n.i, start_ordinal,
                end_ordinal, chunk_hash, model_id, dims, vector, created_at
            FROM compartment_chunk_embeddings, n`);
        const { scans, restore } = countRepairScans(db);
        try {
            registerForRepair(db);
            recordSessionProjectIdentity(db, REPAIR_SESSION, REPAIR_PROJECT);
            expect(hasMisScopedCompartmentChunkEmbeddingsForProject(db, REPAIR_PROJECT)).toBe(true);
            registerForRepair(db);
            expect(scans).toHaveLength(2);
            expect(hasMisScopedCompartmentChunkEmbeddingsForProject(db, REPAIR_PROJECT)).toBe(
                false,
            );
        } finally {
            restore();
        }
    });

    it("scans once across 1000 ctx_search calls interleaved with commits from another process", async () => {
        const db = useTempDb()!;
        const advance = repairClock();
        const compartmentId = seedCompartmentWithFts(db, REPAIR_SESSION);
        recordSessionProjectIdentity(db, REPAIR_SESSION, REPAIR_PROJECT);
        seedRepairChunk(db, compartmentId, REPAIR_PROJECT);
        const tool = createCtxSearchTools({
            db,
            resolveProjectPath: () => REPAIR_PROJECT,
            async ensureProjectRegistered(_directory, connection) {
                registerForRepair(connection);
            },
            readMessages: () => [],
        }).ctx_search;
        const outside = Bun.spawn(
            [
                process.execPath,
                "-e",
                `
            import { Database } from "bun:sqlite";
            const db = new Database(process.argv[1]);
            db.exec("PRAGMA busy_timeout=5000");
            const commit = db.prepare("INSERT OR REPLACE INTO schema_migrations_meta(key, value) VALUES ('other-writer', ?)");
            let count = 0;
            for await (const bytes of Bun.stdin.stream()) {
                for (const _ of bytes) {
                    commit.run(String(++count));
                    process.stdout.write(".");
                }
            }
            db.close();
        `,
                getDatabasePath(db)!,
            ],
            { stdin: "pipe", stdout: "pipe", stderr: "inherit", windowsHide: true },
        );
        const ack = outside.stdout.getReader();
        const writer = new Database(getDatabasePath(db)!);
        const { scans, restore } = countRepairScans(db);
        try {
            for (let i = 0; i < 1_000; i++) {
                outside.stdin.write(".");
                await outside.stdin.flush();
                const commit = await ack.read();
                if (commit.done || commit.value.length !== 1)
                    throw new Error("Missing external commit");
                const result = await tool.execute(
                    { query: "external-writer fixture", sources: ["note"] },
                    { sessionID: REPAIR_SESSION, directory: "/fixture/repair-memo" } as never,
                );
                expect(result).toContain("No results found");
            }
            expect(scans.length).toBe(1);
            writer
                .prepare("UPDATE compartment_chunk_embeddings SET project_path = ?")
                .run("git:wrong");
            advance(REPAIR_INTERVAL_MS - 1);
            registerForRepair(db);
            expect(scans).toHaveLength(1);
            expect(hasMisScopedCompartmentChunkEmbeddingsForProject(db, REPAIR_PROJECT)).toBe(true);
            advance(1);
            registerForRepair(db);
            expect(scans).toHaveLength(2);
            expect(hasMisScopedCompartmentChunkEmbeddingsForProject(db, REPAIR_PROJECT)).toBe(
                false,
            );
        } finally {
            restore();
            writer.close();
            outside.stdin.end();
            expect(await outside.exited).toBe(0);
        }
    });

    it("scans once when the same store is reopened", () => {
        const db = useTempDb()!;
        repairClock();
        registerForRepair(db);
        closeDatabase();
        const reopened = openDatabase()!;
        expect(reopened).not.toBe(db);
        const { scans, restore } = countRepairScans(reopened);
        try {
            registerForRepair(reopened);
            registerForRepair(reopened);
            expect(scans).toEqual([REPAIR_PROJECT]);
        } finally {
            restore();
        }
    });

    it("keeps independent repair deadlines for two projects on one handle", () => {
        const db = useTempDb()!;
        const advance = repairClock();
        const compartmentId = seedCompartmentWithFts(db, REPAIR_SESSION);
        recordSessionProjectIdentity(db, REPAIR_SESSION, REPAIR_PROJECT);
        const other = "git:other-repair-project";
        const { scans, restore } = countRepairScans(db);
        try {
            registerForRepair(db);
            advance(1_000);
            registerForRepair(db, other);
            seedRepairChunk(db, compartmentId, REPAIR_PROJECT);
            advance(REPAIR_INTERVAL_MS - 1_000);
            registerForRepair(db, other);
            registerForRepair(db);
            expect(scans).toEqual([REPAIR_PROJECT, other, REPAIR_PROJECT]);
            advance(1_000);
            registerForRepair(db, other);
            expect(scans).toEqual([REPAIR_PROJECT, other, REPAIR_PROJECT, other]);
        } finally {
            restore();
        }
    });

    it("rescans on schema changes without waiting for the repair deadline", () => {
        const db = useTempDb()!;
        repairClock();
        const { scans, restore } = countRepairScans(db);
        try {
            registerForRepair(db);
            db.exec("CREATE TABLE fixture_schema_change (id INTEGER PRIMARY KEY)");
            registerForRepair(db);
            registerForRepair(db);
            expect(scans).toHaveLength(2);
        } finally {
            restore();
        }
    });

    it("rescans without a readable revision and does not memoize that scan", () => {
        const db = useTempDb()!;
        repairClock();
        let readable = true;
        const { scans, restore } = countRepairScans(db, () => readable);
        try {
            registerForRepair(db);
            readable = false;
            registerForRepair(db);
            expect(scans).toHaveLength(2);
            readable = true;
            registerForRepair(db);
            registerForRepair(db);
            expect(scans).toHaveLength(3);
        } finally {
            restore();
        }
    });

    it("opens the store and repairs misfiled chunks when temp trigger creation fails", () => {
        const error = new Error("cannot create temp triggers during store open");
        const originalExec = Database.prototype.exec;
        const exec = spyOn(Database.prototype, "exec").mockImplementation(function (
            this: Database,
            sql: string,
        ) {
            if (sql.includes("CREATE TEMP TRIGGER IF NOT EXISTS mc_chunk_scope_binding_bi")) {
                throw error;
            }
            return originalExec.call(this, sql);
        });
        const warn = spyOn(logger, "log").mockImplementation(() => {});
        const repairWarnings = () =>
            warn.mock.calls.filter(([message]) =>
                message.includes("chunk scope repair revision unreadable"),
            );
        try {
            const db = useTempDb()!;
            expect(repairWarnings()).toEqual([[expect.any(String), error]]);
            const compartmentId = seedCompartmentWithFts(db, REPAIR_SESSION);
            recordSessionProjectIdentity(db, REPAIR_SESSION, REPAIR_PROJECT);
            seedRepairChunk(db, compartmentId, "git:wrong");
            const { scans, restore } = countRepairScans(db);
            try {
                expect(hasMisScopedCompartmentChunkEmbeddingsForProject(db, REPAIR_PROJECT)).toBe(
                    true,
                );
                registerForRepair(db);
                expect(hasMisScopedCompartmentChunkEmbeddingsForProject(db, REPAIR_PROJECT)).toBe(
                    false,
                );
                registerForRepair(db);
                registerForRepair(db);
                expect(scans).toHaveLength(3);
                expect(repairWarnings()).toEqual([[expect.any(String), error]]);
            } finally {
                restore();
            }
        } finally {
            warn.mockRestore();
            exec.mockRestore();
        }
    });

    it("registers a current identity by reading and probes repairs through project indexes", () => {
        const db = useTempDb();
        const identity = "git:repair-read";
        const config = localConfig("test-model");
        const features = { memoryEnabled: true, gitCommitEnabled: true };
        const prepare = spyOn(db, "prepare");
        registerProjectEmbedding(db, identity, config, features, "/tmp/repair-read");
        expect(
            prepare.mock.calls.filter(([sql]) =>
                String(sql).startsWith("UPDATE compartment_chunk_embeddings"),
            ),
        ).toHaveLength(0);
        prepare.mockRestore();
        const before = (db.prepare("SELECT total_changes() AS count").get() as { count: number })
            .count;
        const exec = spyOn(db, "exec");
        for (let i = 0; i < 4; i++)
            registerProjectEmbedding(db, identity, config, features, "/tmp/repair-read");
        expect(
            (db.prepare("SELECT total_changes() AS count").get() as { count: number }).count,
        ).toBe(before);
        expect(
            exec.mock.calls.filter(([sql]) => String(sql).includes("BEGIN IMMEDIATE")),
        ).toHaveLength(0);
        exec.mockRestore();
        expect(hasMisScopedCompartmentChunkEmbeddingsForProject(db, identity)).toBe(false);
        expect(repairMisScopedCompartmentChunkEmbeddingsForProject(db, identity)).toBe(0);
        const plan = db
            .prepare(
                `EXPLAIN QUERY PLAN SELECT 1 FROM (${MIS_SCOPED_PROJECT_CHUNK_IDS_SQL}) LIMIT 1`,
            )
            .all(identity) as Array<{ detail: string }>;
        const details = plan.map((row) => row.detail);
        // Both id lists come from the indexes alone. A chunk row, with its
        // vector, is only opened by its id.
        expect(details.some((d) => d.includes("COVERING INDEX idx_cce_project_model"))).toBe(true);
        expect(details.some((d) => d.includes("COVERING INDEX idx_cce_session"))).toBe(true);
        expect(
            details.filter((d) => d.includes("idx_cce_") && !d.includes("COVERING INDEX")),
        ).toEqual([]);
        expect(plan.some((row) => row.detail.includes("idx_session_projects_project"))).toBe(true);
        expect(plan.some((row) => row.detail.includes("SCAN compartment_chunk_embeddings"))).toBe(
            false,
        );
        const oldPlan = db
            .prepare(`EXPLAIN QUERY PLAN SELECT id FROM compartment_chunk_embeddings
            WHERE EXISTS (SELECT 1 FROM session_projects sp
                WHERE sp.session_id = compartment_chunk_embeddings.session_id
                AND sp.harness = compartment_chunk_embeddings.harness
                AND sp.project_path <> compartment_chunk_embeddings.project_path
                AND (sp.project_path = ? OR compartment_chunk_embeddings.project_path = ?))`)
            .all(identity, identity) as Array<{ detail: string }>;
        expect(
            oldPlan.some((row) => row.detail.includes("SCAN compartment_chunk_embeddings")),
        ).toBe(true);
    });

    it("finds exactly the chunk rows whose session belongs to another project", () => {
        const db = useTempDb();
        const projects = ["git:one", "git:two", "git:three"];
        // Every pairing of two harnesses' projects (or none) for a session id,
        // with a chunk row per harness and project.
        const choices = [undefined, ...projects];
        const bind = db.prepare(
            "INSERT INTO session_projects(session_id, harness, project_path, updated_at) VALUES (?, ?, ?, 1)",
        );
        for (const [a, first] of choices.entries()) {
            for (const [b, second] of choices.entries()) {
                const session = `ses-${a}-${b}`;
                const compartment = seedCompartmentWithFts(db, session);
                let window = 0;
                if (first) bind.run(session, "opencode", first);
                if (second) bind.run(session, "pi", second);
                for (const harness of ["opencode", "pi"]) {
                    for (const project of projects) {
                        db.prepare(
                            `INSERT INTO compartment_chunk_embeddings
                                (compartment_id, session_id, harness, project_path, window_index,
                                 start_ordinal, end_ordinal, chunk_hash, model_id, dims, vector, created_at)
                             VALUES (?, ?, ?, ?, ?, 1, 1, 'hash', 'model', 1, x'00000000', 1)`,
                        ).run(compartment, session, harness, project, window++);
                    }
                }
            }
        }
        const read = db.prepare(`SELECT e.id FROM compartment_chunk_embeddings e
            JOIN session_projects sp ON sp.session_id = e.session_id AND sp.harness = e.harness
            WHERE sp.project_path <> e.project_path
              AND (sp.project_path = ? OR e.project_path = ?) ORDER BY e.id`);
        for (const project of [...projects, "git:unknown"]) {
            const found = db
                .prepare(`SELECT id FROM (${MIS_SCOPED_PROJECT_CHUNK_IDS_SQL}) ORDER BY id`)
                .all(project);
            expect(found).toEqual(read.all(project, project));
            expect(found.length > 0).toBe(projects.includes(project));
        }
    });

    it("repairs chunk rows stamped with a different project than their session owner", async () => {
        const db = useTempDb();
        const compartmentId = seedCompartmentWithFts(db, "ses-repair");
        const windows = chunkCanonicalText("[1] U: hello", 1, 1, 10_000);
        replaceCompartmentChunkEmbeddings(
            db,
            windows.map((window) => ({
                compartmentId,
                sessionId: "ses-repair",
                projectPath: "git:wrong",
                window,
                modelId: "chunk:model",
                vector: new Float32Array([1, 0]),
            })),
        );

        recordSessionProjectIdentity(db, "ses-repair", "git:right");

        expect(
            await loadCompartmentChunkEmbeddingsForSearch(
                db,
                "ses-repair",
                "git:wrong",
                "chunk:model",
            ),
        ).toHaveLength(0);
        expect(
            await loadCompartmentChunkEmbeddingsForSearch(
                db,
                "ses-repair",
                "git:right",
                "chunk:model",
            ),
        ).toHaveLength(1);
    });

    for (const mode of ["session", "registration"])
        it(`caps ${mode}-scoped chunk repair work per observation`, async () => {
            const db = useTempDb();
            const compartmentId = seedCompartmentWithFts(db, "ses-repair-batched");
            const windows = chunkCanonicalText("[1] U: hello", 1, 1, 10_000);
            replaceCompartmentChunkEmbeddings(
                db,
                windows.map((window) => ({
                    compartmentId,
                    sessionId: "ses-repair-batched",
                    projectPath: "git:wrong",
                    window,
                    modelId: "chunk:model",
                    vector: new Float32Array([1, 0]),
                })),
            );
            db.prepare(
                `WITH RECURSIVE seq(n) AS (
                 SELECT 1
                 UNION ALL
                 SELECT n + 1 FROM seq WHERE n < 149
             )
             INSERT INTO compartment_chunk_embeddings(
                 compartment_id, session_id, project_path, harness, window_index,
                 start_ordinal, end_ordinal, chunk_hash, model_id, dims, vector, created_at
             )
             SELECT base.compartment_id, base.session_id, base.project_path, base.harness, seq.n,
                    base.start_ordinal, base.end_ordinal, base.chunk_hash || '-' || seq.n,
                    base.model_id, base.dims, base.vector, base.created_at
             FROM compartment_chunk_embeddings base
             CROSS JOIN seq
             WHERE base.compartment_id = ? AND base.model_id = ? AND base.window_index = 0`,
            ).run(compartmentId, "chunk:model");

            if (mode === "session")
                recordSessionProjectIdentity(db, "ses-repair-batched", "git:right");
            else {
                db.prepare(`INSERT OR IGNORE INTO session_projects(session_id, harness, project_path, updated_at)
                SELECT session_id, harness, 'git:right', 0 FROM compartment_chunk_embeddings WHERE compartment_id=? LIMIT 1`).run(
                    compartmentId,
                );
                registerProjectEmbedding(
                    db,
                    "git:right",
                    localConfig("repair-model"),
                    { memoryEnabled: true, gitCommitEnabled: false },
                    "/tmp/repair",
                );
            }
            expect(
                db
                    .prepare(
                        "SELECT COUNT(*) AS count FROM compartment_chunk_embeddings WHERE session_id = ? AND project_path = ?",
                    )
                    .get("ses-repair-batched", "git:right"),
            ).toEqual({ count: mode === "session" ? 100 : 25 });

            if (mode === "session")
                recordSessionProjectIdentity(db, "ses-repair-batched", "git:right");
            else {
                db.prepare(`INSERT OR IGNORE INTO session_projects(session_id, harness, project_path, updated_at)
                SELECT session_id, harness, 'git:right', 0 FROM compartment_chunk_embeddings WHERE compartment_id=? LIMIT 1`).run(
                    compartmentId,
                );
                registerProjectEmbedding(
                    db,
                    "git:right",
                    localConfig("repair-model"),
                    { memoryEnabled: true, gitCommitEnabled: false },
                    "/tmp/repair",
                );
            }
            expect(
                db
                    .prepare(
                        "SELECT COUNT(*) AS count FROM compartment_chunk_embeddings WHERE session_id = ? AND project_path = ?",
                    )
                    .get("ses-repair-batched", "git:right"),
            ).toEqual({ count: mode === "session" ? 150 : 50 });
            if (mode === "registration") {
                expect(await drainProjectEmbeddingIdentityMaintenance(db, "git:right")).toBe(4);
                expect(
                    db
                        .prepare(
                            "SELECT COUNT(*) AS count FROM compartment_chunk_embeddings WHERE session_id = ? AND project_path = ?",
                        )
                        .get("ses-repair-batched", "git:right"),
                ).toEqual({ count: 150 });
            }
        });

    // Issue 543: history embedding is not a memory feature. With memory off and
    // a provider configured, the passive backfill still embeds compartments,
    // but memory rows are never embedded.
    it("backfills compartment chunks when memory is disabled but embeds no memories", async () => {
        _setTestProviderFactoryForProject(
            (config) =>
                new FakeEmbeddingProvider(config.provider === "local" ? config.model : "off"),
        );
        const db = useTempDb();
        seedCompartmentWithFts(db, "ses-memory-off");
        recordSessionProjectIdentity(db, "ses-memory-off", "git:off");
        const snapshot = registerProjectEmbedding(
            db,
            "git:off",
            localConfig("model-a"),
            { memoryEnabled: false, gitCommitEnabled: false },
            "/tmp/off",
        );
        insertMemory(db, {
            projectPath: "git:off",
            category: "CONSTRAINTS",
            content: "A memory left over from before memory was turned off.",
        });
        expect(snapshot.enabled).toBe(false);
        expect(snapshot.historyEnabled).toBe(true);

        const result = await sweepAllRegisteredProjects(db, 5);
        expect(result.chunksEmbedded).toBe(1);
        expect(result.memoriesEmbedded).toBe(0);
        expect(
            await loadCompartmentChunkEmbeddingsForSearch(
                db,
                "ses-memory-off",
                "git:off",
                currentChunkModelId("git:off"),
            ),
        ).toHaveLength(1);
        expect(db.prepare("SELECT COUNT(*) AS count FROM memory_embeddings").get()).toEqual({
            count: 0,
        });
        const coverage = getEmbeddingCoverageStatus(db, "git:off", "ses-memory-off");
        expect(coverage.enabled).toBe(true);
        expect(coverage.session).toEqual({ embedded: 1, total: 1 });
        expect(coverage.memories).toEqual({ embedded: 0, total: 0, memoryEnabled: false });
    });

    it("embeds nothing when the embedding provider is off", async () => {
        let providerCalls = 0;
        _setTestProviderFactoryForProject((config) => {
            providerCalls += 1;
            return new FakeEmbeddingProvider(config.provider === "local" ? config.model : "off");
        });
        const db = useTempDb();
        seedCompartmentWithFts(db, "ses-provider-off");
        recordSessionProjectIdentity(db, "ses-provider-off", "git:provider-off");
        const snapshot = registerProjectEmbedding(
            db,
            "git:provider-off",
            { provider: "off" },
            { memoryEnabled: true, gitCommitEnabled: false },
            "/tmp/provider-off",
        );
        insertMemory(db, {
            projectPath: "git:provider-off",
            category: "CONSTRAINTS",
            content: "A memory that must stay unembedded while the provider is off.",
        });
        expect(snapshot.enabled).toBe(false);
        expect(snapshot.historyEnabled).toBe(false);

        const result = await sweepAllRegisteredProjects(db, 5);
        expect(result).toMatchObject({ chunksEmbedded: 0, memoriesEmbedded: 0 });
        const outcome = await embedSessionCompartmentChunks(
            db,
            "git:provider-off",
            "ses-provider-off",
        );
        expect(outcome.status).toBe("disabled");
        expect(
            db.prepare("SELECT COUNT(*) AS count FROM compartment_chunk_embeddings").get(),
        ).toEqual({ count: 0 });
        expect(db.prepare("SELECT COUNT(*) AS count FROM memory_embeddings").get()).toEqual({
            count: 0,
        });
        expect(providerCalls).toBe(0);
        expect(getEmbeddingCoverageStatus(db, "git:provider-off", "ses-provider-off").enabled).toBe(
            false,
        );
    });

    it("re-embeds chunks but preserves memory vectors when max_input_tokens changes", async () => {
        _setTestProviderFactoryForProject(
            (config) =>
                new FakeEmbeddingProvider(config.provider === "local" ? config.model : "off"),
        );
        const db = useTempDb();
        seedCompartmentWithFts(db, "ses-window");
        const firstSnapshot = registerProjectEmbedding(
            db,
            "git:window",
            localConfig("model-a", 1),
            { memoryEnabled: true, gitCommitEnabled: false },
            "/tmp/window",
        );
        const memory = insertMemory(db, {
            projectPath: "git:window",
            category: "CONSTRAINTS",
            content: "Preserve provider-scoped memory vectors across chunk window changes.",
        });
        saveEmbedding(db, memory.id, new Float32Array([1, 2]), firstSnapshot.modelId);

        const first = await embedSessionCompartmentChunks(db, "git:window", "ses-window");
        expect(first.status).toBe("done");
        expect(
            await loadCompartmentChunkEmbeddingsForSearch(
                db,
                "ses-window",
                "git:window",
                firstSnapshot.chunkModelId,
            ),
        ).not.toHaveLength(0);

        registerProjectEmbedding(
            db,
            "git:window",
            localConfig("model-a", 10_000),
            { memoryEnabled: true, gitCommitEnabled: false },
            "/tmp/window",
        );

        expect(getStoredModelId(db, "git:window")).toBe(firstSnapshot.modelId);
        expect(
            await loadCompartmentChunkEmbeddingsForSearch(
                db,
                "ses-window",
                "git:window",
                currentChunkModelId("git:window"),
            ),
        ).toHaveLength(0);
        expect(
            await loadCompartmentChunkEmbeddingsForSearch(
                db,
                "ses-window",
                "git:window",
                firstSnapshot.chunkModelId,
            ),
        ).not.toHaveLength(0);

        const second = await embedSessionCompartmentChunks(db, "git:window", "ses-window");
        expect(second.status).toBe("done");
        expect(second.embedded).toBe(1);
        expect(
            await loadCompartmentChunkEmbeddingsForSearch(
                db,
                "ses-window",
                "git:window",
                currentChunkModelId("git:window"),
            ),
        ).toHaveLength(1);
    });

    it("auto chunk drain defers compartments whose legacy FTS span is not mapped", async () => {
        let providerCalls = 0;
        _setTestProviderFactoryForProject(
            (config) =>
                new (class extends FakeEmbeddingProvider {
                    override async embedBatch(texts: string[]): Promise<Float32Array[]> {
                        providerCalls += 1;
                        return super.embedBatch(texts);
                    }
                })(config.provider === "local" ? config.model : "off"),
        );
        const db = useTempDb();
        db.prepare(
            "UPDATE message_fts_rowid_map_backfill_state SET completed = 0, watermark_rowid = 0 WHERE id = 1",
        ).run();
        appendCompartments(db, "ses-unmapped", [
            {
                sequence: 0,
                startMessage: 1,
                endMessage: 1,
                startMessageId: "u1",
                endMessageId: "u1",
                title: "Deferred legacy span",
                content: "summary must not hide an unmapped transcript",
                p1: "summary must not hide an unmapped transcript",
            },
        ]);
        db.prepare(
            "INSERT INTO message_history_fts (session_id, message_ordinal, message_id, role, content) VALUES ('ses-unmapped', 1, 'u1', 'user', 'legacy transcript')",
        ).run();
        registerProjectEmbedding(
            db,
            "git:unmapped",
            localConfig("model-a"),
            { memoryEnabled: true, gitCommitEnabled: false },
            "/tmp/unmapped",
        );
        recordSessionProjectIdentity(db, "ses-unmapped", "git:unmapped");

        expect(await embedUnembeddedCompartmentChunksForProject(db, "git:unmapped")).toBe(0);
        expect(providerCalls).toBe(0);
        expect(
            await loadCompartmentChunkEmbeddingsForSearch(
                db,
                "ses-unmapped",
                "git:unmapped",
                currentChunkModelId("git:unmapped"),
            ),
        ).toHaveLength(0);
    });

    it("embedSessionCompartmentChunks drains a whole session and reports progress", async () => {
        _setTestProviderFactoryForProject(
            (config) =>
                new FakeEmbeddingProvider(config.provider === "local" ? config.model : "off"),
        );
        const db = useTempDb();
        // Three compartments in the session, plus one in a DIFFERENT session
        // that must NOT be touched (session-scoped, not project-scoped).
        seedManyCompartmentsWithFts(db, "ses-embed", 3);
        seedCompartmentWithFts(db, "ses-other");
        registerProjectEmbedding(
            db,
            "git:embed",
            localConfig("model-a"),
            { memoryEnabled: true, gitCommitEnabled: false },
            "/tmp/embed",
        );

        const progress: Array<{ embedded: number; total: number }> = [];
        const outcome = await embedSessionCompartmentChunks(db, "git:embed", "ses-embed", {
            batchSize: 1,
            onProgress: (p) => progress.push({ ...p }),
        });

        expect(outcome.status).toBe("done");
        expect(outcome.embedded).toBe(3);
        expect(outcome.total).toBe(3);
        // Progress is monotonic and ends at total; the only session embedded is ses-embed.
        expect(progress.at(-1)).toEqual({ embedded: 3, total: 3 });
        expect(
            (
                await loadCompartmentChunkEmbeddingsForSearch(
                    db,
                    "ses-embed",
                    "git:embed",
                    currentChunkModelId("git:embed"),
                )
            ).length,
        ).toBeGreaterThanOrEqual(3);
        expect(
            await loadCompartmentChunkEmbeddingsForSearch(
                db,
                "ses-other",
                "git:embed",
                currentChunkModelId("git:embed"),
            ),
        ).toHaveLength(0);

        // Idempotent: a second run finds nothing.
        const again = await embedSessionCompartmentChunks(db, "git:embed", "ses-embed");
        expect(again.status).toBe("nothing");
        expect(again.total).toBe(0);
    });

    it("embedSessionCompartmentChunks reports stalled when the provider returns null vectors", async () => {
        // Provider that yields null for every text → no compartment can persist.
        _setTestProviderFactoryForProject(
            (config) =>
                new (class extends FakeEmbeddingProvider {
                    override async embedBatch(texts: string[]): Promise<Float32Array[]> {
                        return texts.map(() => null as unknown as Float32Array);
                    }
                })(config.provider === "local" ? config.model : "off"),
        );
        const db = useTempDb();
        seedManyCompartmentsWithFts(db, "ses-stall", 2);
        registerProjectEmbedding(
            db,
            "git:stall",
            localConfig("model-a"),
            { memoryEnabled: true, gitCommitEnabled: false },
            "/tmp/stall",
        );

        const outcome = await embedSessionCompartmentChunks(db, "git:stall", "ses-stall", {
            batchSize: 1,
        });
        expect(outcome.status).toBe("stalled");
        expect(outcome.embedded).toBe(0);
        if (outcome.status === "stalled") {
            expect(outcome.remaining).toBe(2);
        }
    });

    it("embedSessionCompartmentChunks caps windows per provider call across compartments", async () => {
        const callWindowCounts: number[] = [];
        _setTestProviderFactoryForProject(
            (config) =>
                new (class extends FakeEmbeddingProvider {
                    override async embedBatch(texts: string[]): Promise<Float32Array[]> {
                        callWindowCounts.push(texts.length);
                        return super.embedBatch(texts);
                    }
                })(config.provider === "local" ? config.model : "off"),
        );
        const db = useTempDb();
        // 20 single-window compartments + a large batchSize so the drain selects
        // many at once — the per-call WINDOW cap (16) must split them across
        // multiple provider calls even though they fit in one candidate query.
        const sessionId = "ses-manycomp";
        seedManyCompartmentsWithFts(db, sessionId, 20);
        registerProjectEmbedding(
            db,
            "git:manycomp",
            localConfig("model-a"),
            { memoryEnabled: true, gitCommitEnabled: false },
            "/tmp/manycomp",
        );

        const outcome = await embedSessionCompartmentChunks(db, "git:manycomp", sessionId, {
            batchSize: 20,
        });
        expect(outcome.status).toBe("done");
        expect(outcome.embedded).toBe(20);
        // No single provider call exceeded the window cap, and 20 one-window
        // compartments required more than one call (20 > 16).
        expect(callWindowCounts.length).toBeGreaterThan(1);
        expect(Math.max(...callWindowCounts)).toBeLessThanOrEqual(16);
    });

    // Issue 543: the session drain (manual /ctx-embed and the automatic
    // per-session trigger) embeds history with memory off.
    it("embedSessionCompartmentChunks embeds history when memory is off", async () => {
        _setTestProviderFactoryForProject(
            (config) =>
                new FakeEmbeddingProvider(config.provider === "local" ? config.model : "off"),
        );
        const db = useTempDb();
        seedCompartmentWithFts(db, "ses-off");
        registerProjectEmbedding(
            db,
            "git:embed-off",
            localConfig("model-a"),
            { memoryEnabled: false, gitCommitEnabled: false },
            "/tmp/embed-off",
        );

        const outcome = await embedSessionCompartmentChunks(db, "git:embed-off", "ses-off");
        expect(outcome.status).toBe("done");
        expect(outcome.embedded).toBe(1);
    });

    it("embedSessionCompartmentChunks aborts cleanly on signal", async () => {
        _setTestProviderFactoryForProject(
            (config) =>
                new FakeEmbeddingProvider(config.provider === "local" ? config.model : "off"),
        );
        const db = useTempDb();
        seedManyCompartmentsWithFts(db, "ses-abort", 4);
        registerProjectEmbedding(
            db,
            "git:abort",
            localConfig("model-a"),
            { memoryEnabled: true, gitCommitEnabled: false },
            "/tmp/abort",
        );

        const controller = new AbortController();
        const outcome = await embedSessionCompartmentChunks(db, "git:abort", "ses-abort", {
            batchSize: 1,
            signal: controller.signal,
            onProgress: ({ embedded }) => {
                if (embedded >= 2) controller.abort();
            },
        });

        expect(outcome.status).toBe("aborted");
        expect(outcome.embedded).toBeGreaterThanOrEqual(2);
        expect(outcome.embedded).toBeLessThan(4);
    });

    it("uses the new shadow batch epoch without changing stored vector identity", async () => {
        const db = useTempDb();
        const project = "git:shadow-batch-epoch";
        const { config, requests, advanceEpoch } = installSynapseEpochFixture();
        const first = registerProjectShadowEmbedding(db, project, config(1), "/repo")!;

        async function embedMemory(content: string) {
            const { id } = insertMemory(db, {
                projectPath: project,
                category: "CONSTRAINTS",
                content,
            });
            enqueueShadowEmbeddingItems(project, "memory", [String(id)]);
            await flushShadowEmbeddingBacklog(project);
            return id;
        }

        const oldId = await embedMemory("old memory");
        expect(loadAllEmbeddings(db, project, first.modelId).get(oldId)?.embedding).toEqual(
            new Float32Array([1, 1]),
        );

        advanceEpoch();
        const second = registerProjectShadowEmbedding(db, project, config(2), "/repo");
        const newId = await embedMemory("new memory");

        expect(requests).toEqual([
            { method: "embed.batch", requiredEpoch: 1 },
            { method: "embed.batch", requiredEpoch: 2 },
        ]);
        expect(second).toMatchObject({
            providerIdentity: first.providerIdentity,
            modelId: first.modelId,
            chunkModelId: first.chunkModelId,
        });
        expect(getShadowEmbeddingMeasurementCohort(project)?.epoch).toBe(2);
        const stored = loadAllEmbeddings(db, project, first.modelId);
        expect(stored.get(oldId)?.embedding).toEqual(new Float32Array([1, 1]));
        expect(stored.get(newId)?.embedding).toEqual(new Float32Array([2, 1]));
    });

    it("replaces an initialized shadow query provider when only the epoch changes", async () => {
        const db = useTempDb();
        const project = "git:shadow-query-epoch";
        const { config, requests, providers, advanceEpoch } = installSynapseEpochFixture();
        registerProjectShadowEmbedding(db, project, config(1), "/repo");
        expect(await embedShadowTextForProject(project, "before")).toEqual(
            new Float32Array([1, 1]),
        );
        expect(providers[0]?.isLoaded()).toBe(true);

        advanceEpoch();
        registerProjectShadowEmbedding(db, project, config(2), "/repo");
        const result = await embedShadowTextForProject(project, "after");

        expect(requests).toEqual([
            { method: "embed.query", requiredEpoch: 1 },
            { method: "embed.query", requiredEpoch: 2 },
        ]);
        expect(result).toEqual(new Float32Array([2, 1]));
        expect(providers).toHaveLength(2);
        expect(providers[0]?.isLoaded()).toBe(false);
        expect(providers[1]?.isLoaded()).toBe(true);
    });

    it("keeps primary epoch-based replacement separate from stored vector identity", async () => {
        const db = useTempDb();
        const project = "git:primary-epoch";
        const { config, requests, providers, advanceEpoch } = installSynapseEpochFixture();
        const register = (epoch: number) =>
            registerProjectEmbedding(
                db,
                project,
                config(epoch),
                { memoryEnabled: true, gitCommitEnabled: false },
                "/repo",
            );
        const first = register(1);
        expect((await embedTextForProject(project, "before"))?.vector).toEqual(
            new Float32Array([1, 1]),
        );
        expect(register(1).generation).toBe(first.generation);
        expect((await embedTextForProject(project, "same epoch"))?.vector).toEqual(
            new Float32Array([1, 1]),
        );
        expect(providers).toHaveLength(1);

        advanceEpoch();
        const second = register(2);
        expect((await embedTextForProject(project, "after"))?.vector).toEqual(
            new Float32Array([2, 1]),
        );
        expect(requests.map(({ requiredEpoch }) => requiredEpoch)).toEqual([1, 1, 2]);
        expect(second.runtimeFingerprint).not.toBe(first.runtimeFingerprint);
        expect(second.generation).toBeGreaterThan(first.generation);
        expect(second).toMatchObject({
            providerIdentity: first.providerIdentity,
            modelId: first.modelId,
            chunkModelId: first.chunkModelId,
        });
        expect(providers).toHaveLength(2);
        expect(providers[0]?.isLoaded()).toBe(false);
    });

    it("keeps completed shadow backfill coverage when only the epoch changes", async () => {
        const db = useTempDb();
        const project = "git:shadow-backfill-epoch";
        const { config, requests, advanceEpoch } = installSynapseEpochFixture();
        const primary = registerProjectEmbedding(
            db,
            project,
            localConfig("model-primary"),
            { memoryEnabled: true, gitCommitEnabled: false },
            "/repo",
        );
        const { id } = insertMemory(db, {
            projectPath: project,
            category: "CONSTRAINTS",
            content: "memory with a primary vector",
        });
        saveEmbedding(db, id, new Float32Array([0, 1]), primary.modelId);

        const first = registerProjectShadowEmbedding(db, project, config(1), "/repo")!;
        await flushShadowEmbeddingBacklog(project);
        expect(requests).toEqual([{ method: "embed.batch", requiredEpoch: 1 }]);
        expect(loadAllEmbeddings(db, project, first.modelId).get(id)?.embedding).toEqual(
            new Float32Array([1, 1]),
        );

        advanceEpoch();
        const second = registerProjectShadowEmbedding(db, project, config(2), "/repo");
        await flushShadowEmbeddingBacklog(project);

        expect(getShadowEmbeddingMeasurementCohort(project)?.epoch).toBe(2);
        expect(requests).toEqual([{ method: "embed.batch", requiredEpoch: 1 }]);
        expect(second).toMatchObject({ modelId: first.modelId, chunkModelId: first.chunkModelId });
        expect(getShadowBackfillRemaining(db, project)).toEqual({ memory: 0, commit: 0, chunk: 0 });
        expect(loadAllEmbeddings(db, project, first.modelId).get(id)?.embedding).toEqual(
            new Float32Array([1, 1]),
        );
    });

    it("getShadowBackfillStopReason returns drained after a successful shadow backfill", async () => {
        _setTestProviderFactoryForProject(
            (config) =>
                new FakeEmbeddingProvider(config.provider === "local" ? config.model : "shadow"),
        );
        const db = useTempDb();
        const projectIdentity = "git:stop-drained";
        registerProjectEmbedding(
            db,
            projectIdentity,
            localConfig("model-primary"),
            { memoryEnabled: true, gitCommitEnabled: false },
            "/tmp/stop-drained",
        );
        // Seed a few primary memories so the shadow backfill has work to do.
        for (let i = 0; i < 3; i++) {
            const memory = insertMemory(db, {
                projectPath: projectIdentity,
                category: "CONSTRAINTS",
                content: `drained memory ${i}`,
            });
            saveEmbedding(db, memory.id, new Float32Array([i, 1]), currentModelId(projectIdentity));
        }

        registerProjectShadowEmbedding(
            db,
            projectIdentity,
            {
                provider: "synapse",
                model: "synapse-model",
                synapse_fingerprint: "fp-drained",
            } as unknown as EmbeddingConfig,
            "/tmp/stop-drained",
        );
        await flushShadowEmbeddingBacklog(projectIdentity);

        expect(getShadowBackfillStopReason(projectIdentity, "memory")).toBe("drained");
    });

    it("getShadowBackfillStopReason returns stalled_no_progress when the provider cannot embed", async () => {
        // Provider that yields null for every text → nothing persists → the
        // pump sees the same missing ids twice and retires the scope as stalled.
        _setTestProviderFactoryForProject(
            (config) =>
                new (class extends FakeEmbeddingProvider {
                    override async embedBatch(texts: string[]): Promise<Float32Array[]> {
                        return texts.map(() => null as unknown as Float32Array);
                    }
                })(config.provider === "local" ? config.model : "shadow"),
        );
        const db = useTempDb();
        const projectIdentity = "git:stop-stalled";
        registerProjectEmbedding(
            db,
            projectIdentity,
            localConfig("model-primary"),
            { memoryEnabled: true, gitCommitEnabled: false },
            "/tmp/stop-stalled",
        );
        for (let i = 0; i < 3; i++) {
            const memory = insertMemory(db, {
                projectPath: projectIdentity,
                category: "CONSTRAINTS",
                content: `stalled memory ${i}`,
            });
            saveEmbedding(db, memory.id, new Float32Array([i, 1]), currentModelId(projectIdentity));
        }

        registerProjectShadowEmbedding(
            db,
            projectIdentity,
            {
                provider: "synapse",
                model: "synapse-model",
                synapse_fingerprint: "fp-stalled",
            } as unknown as EmbeddingConfig,
            "/tmp/stop-stalled",
        );
        await flushShadowEmbeddingBacklog(projectIdentity);

        expect(getShadowBackfillStopReason(projectIdentity, "memory")).toBe("stalled_no_progress");
    });

    it("re-arms a stalled shadow backfill only for an explicit manual run after recovery", async () => {
        let now = Date.now();
        _setShadowBackfillNowForTests(() => now);
        let providerRecovered = false;
        _setTestProviderFactoryForProject((config) => {
            if (config.provider === "local") return new FakeEmbeddingProvider(config.model);
            return new (class extends FakeEmbeddingProvider {
                override async embedBatch(texts: string[]): Promise<Float32Array[]> {
                    return providerRecovered
                        ? super.embedBatch(texts)
                        : texts.map(() => null as unknown as Float32Array);
                }
            })("shadow");
        });
        const db = useTempDb();
        const projectIdentity = "git:shadow-rearm";
        registerProjectEmbedding(
            db,
            projectIdentity,
            localConfig("model-primary"),
            { memoryEnabled: true, gitCommitEnabled: false },
            "/tmp/shadow-rearm",
        );
        for (let i = 0; i < 3; i++) {
            const memory = insertMemory(db, {
                projectPath: projectIdentity,
                category: "CONSTRAINTS",
                content: `recoverable shadow memory ${i}`,
            });
            saveEmbedding(db, memory.id, new Float32Array([i, 1]), currentModelId(projectIdentity));
        }
        const shadowConfig = {
            provider: "synapse",
            model: "synapse-model",
            synapse_fingerprint: "fp-rearm",
        } as unknown as EmbeddingConfig;
        const first = registerProjectShadowEmbedding(
            db,
            projectIdentity,
            shadowConfig,
            "/tmp/shadow-rearm",
        );
        await flushShadowEmbeddingBacklog(projectIdentity);
        expect(getShadowBackfillStopReason(projectIdentity, "memory")).toBe("stalled_no_progress");

        providerRecovered = true;
        const repeated = registerProjectShadowEmbedding(
            db,
            projectIdentity,
            shadowConfig,
            "/tmp/shadow-rearm",
        );
        expect(repeated?.generation).toBe(first?.generation);
        await flushShadowEmbeddingBacklog(projectIdentity);
        expect(getShadowBackfillStopReason(projectIdentity, "memory")).toBe("stalled_no_progress");
        expect(loadAllEmbeddings(db, projectIdentity, repeated!.modelId).size).toBe(0);

        now += 60 * 60 * 1000 + 1;
        registerProjectShadowEmbedding(db, projectIdentity, shadowConfig, "/tmp/shadow-rearm", {
            manualBackfill: true,
        });
        await flushShadowEmbeddingBacklog(projectIdentity);
        expect(getShadowBackfillStopReason(projectIdentity, "memory")).toBe("drained");
        expect(loadAllEmbeddings(db, projectIdentity, repeated!.modelId).size).toBe(3);
    });

    it("discards shadow vectors when the registration is retired while the provider call is in flight", async () => {
        const db = useTempDb();
        const projectIdentity = "git:shadow-retired-in-flight";
        registerProjectEmbedding(
            db,
            projectIdentity,
            localConfig("model-primary"),
            { memoryEnabled: true, gitCommitEnabled: false },
            "/tmp/shadow-retired-in-flight",
        );
        for (let i = 0; i < 3; i++) {
            const memory = insertMemory(db, {
                projectPath: projectIdentity,
                category: "CONSTRAINTS",
                content: `retired shadow memory ${i}`,
            });
            saveEmbedding(db, memory.id, new Float32Array([i, 1]), currentModelId(projectIdentity));
        }
        const shadowConfig = {
            provider: "synapse",
            model: "synapse-model",
            synapse_fingerprint: "fp-retired-in-flight",
        } as unknown as EmbeddingConfig;
        let returnedShadowVectors = 0;
        // Retire the shadow from inside the provider call. processShadowQueueItem
        // captures the registration before awaiting, so this reproduces the
        // unregister-during-embed window: without a post-await re-check the
        // returned vectors are written under a registration that no longer exists.
        _setTestProviderFactoryForProject(
            () =>
                new (class extends FakeEmbeddingProvider {
                    override async embedBatch(texts: string[]): Promise<Float32Array[]> {
                        unregisterProjectShadowEmbedding(projectIdentity);
                        const vectors = texts.map(
                            (text) => new Float32Array([text.length, this.modelId.length]),
                        );
                        returnedShadowVectors += vectors.length;
                        return vectors;
                    }
                })("shadow"),
        );
        const registration = registerProjectShadowEmbedding(
            db,
            projectIdentity,
            shadowConfig,
            "/tmp/shadow-retired-in-flight",
        );
        await flushShadowEmbeddingBacklog(projectIdentity);

        expect(returnedShadowVectors).toBeGreaterThan(0);
        expect(loadAllEmbeddings(db, projectIdentity, registration!.modelId).size).toBe(0);
    });

    it("discards commit shadow vectors when the registration is retired during the embed call", async () => {
        const db = useTempDb();
        const projectIdentity = "git:shadow-retired-commit-in-flight";
        registerProjectEmbedding(
            db,
            projectIdentity,
            localConfig("model-primary"),
            { memoryEnabled: false, gitCommitEnabled: true },
            "/tmp/shadow-retired-commit-in-flight",
        );
        const commits = ["c-a", "c-b", "c-c"].map((seed) => makeGitCommit(seed, 1000));
        upsertCommits(db, projectIdentity, commits);
        const primaryModelId = currentModelId(projectIdentity);
        for (const commit of commits) {
            saveCommitEmbedding(db, commit.sha, new Float32Array([1, 1]), primaryModelId);
        }
        let returnedShadowVectors = 0;
        _setTestProviderFactoryForProject(
            () =>
                new (class extends FakeEmbeddingProvider {
                    override async embedBatch(texts: string[]): Promise<Float32Array[]> {
                        unregisterProjectShadowEmbedding(projectIdentity);
                        const vectors = texts.map(
                            (text) => new Float32Array([text.length, this.modelId.length]),
                        );
                        returnedShadowVectors += vectors.length;
                        return vectors;
                    }
                })("shadow"),
        );
        const registration = registerProjectShadowEmbedding(
            db,
            projectIdentity,
            {
                provider: "synapse",
                model: "synapse-model",
                synapse_fingerprint: "fp-retired-commit",
            } as unknown as EmbeddingConfig,
            "/tmp/shadow-retired-commit-in-flight",
        );
        await flushShadowEmbeddingBacklog(projectIdentity);

        expect(returnedShadowVectors).toBeGreaterThan(0);
        expect(countEmbeddedCommits(db, projectIdentity, registration!.modelId)).toBe(0);
    });

    it("discards chunk shadow vectors when the registration is retired during the embed call", async () => {
        const db = useTempDb();
        const projectIdentity = "git:shadow-retired-chunk-in-flight";
        const sessionId = "ses-shadow-retired-chunk-in-flight";
        registerProjectEmbedding(
            db,
            projectIdentity,
            localConfig("model-primary", 512),
            { memoryEnabled: true, gitCommitEnabled: false },
            "/tmp/shadow-retired-chunk-in-flight",
        );
        recordSessionProjectIdentity(db, sessionId, projectIdentity);
        appendCompartments(db, sessionId, [
            {
                sequence: 0,
                startMessage: 1,
                endMessage: 1,
                startMessageId: "a1",
                endMessageId: "a1",
                title: "Retired chunk",
                content: "large transcript",
                p1: "large transcript",
            },
        ]);
        const content = Array.from({ length: 2_000 }, (_, index) => `token-${index}`).join(" ");
        const ftsRow = db
            .prepare(
                "INSERT INTO message_history_fts (session_id, message_ordinal, message_id, role, content) VALUES (?, 1, 'a1', 'assistant', ?)",
            )
            .run(sessionId, content) as { lastInsertRowid: number | bigint };
        recordMessageFtsRowid(db, sessionId, 1, ftsRow.lastInsertRowid);
        let returnedShadowVectors = 0;
        _setTestProviderFactoryForProject((config) =>
            config.provider === "synapse"
                ? // Only the shadow lane retires itself mid-embed; the primary lane
                  // must embed normally so the shadow has a row to mirror.
                  new (class extends FakeEmbeddingProvider {
                      override async embedBatch(texts: string[]): Promise<Float32Array[]> {
                          unregisterProjectShadowEmbedding(projectIdentity);
                          const vectors = texts.map(
                              (text) => new Float32Array([text.length, this.modelId.length]),
                          );
                          returnedShadowVectors += vectors.length;
                          return vectors;
                      }
                  })(config.model)
                : new FakeEmbeddingProvider(config.model),
        );
        // Seed the primary chunk lane so the shadow lane has a row to mirror.
        expect(await embedUnembeddedCompartmentChunksForProject(db, projectIdentity, 8)).toBe(1);

        const registration = registerProjectShadowEmbedding(
            db,
            projectIdentity,
            {
                provider: "synapse",
                model: "synapse-model",
                synapse_fingerprint: "fp-retired-chunk",
            } as unknown as EmbeddingConfig,
            "/tmp/shadow-retired-chunk-in-flight",
        );
        // Positive control: the fixture must produce a chunk candidate, otherwise
        // "no rows written" would hold for the wrong reason.
        expect(getShadowBackfillRemaining(db, projectIdentity).chunk).toBe(1);

        await flushShadowEmbeddingBacklog(projectIdentity);

        expect(returnedShadowVectors).toBeGreaterThan(0);
        expect(
            countRows(
                db,
                "SELECT COUNT(*) AS count FROM compartment_chunk_embeddings WHERE model_id = ?",
                registration!.chunkModelId,
            ),
        ).toBe(0);
    });

    it("assigns a fresh generation when the same shadow identity is retired and re-armed", () => {
        const db = useTempDb();
        const projectIdentity = "git:shadow-same-identity-rearm";
        _setTestProviderFactoryForProject(() => new FakeEmbeddingProvider("test"));
        registerProjectEmbedding(
            db,
            projectIdentity,
            localConfig("model-primary"),
            { memoryEnabled: true, gitCommitEnabled: false },
            "/tmp/shadow-same-identity-rearm",
        );
        const shadowConfig = {
            provider: "synapse",
            model: "synapse-model",
            synapse_fingerprint: "fp-same-identity-rearm",
        } as unknown as EmbeddingConfig;
        const first = registerProjectShadowEmbedding(
            db,
            projectIdentity,
            shadowConfig,
            "/tmp/shadow-same-identity-rearm",
        );

        unregisterProjectShadowEmbedding(projectIdentity);
        const rearmed = registerProjectShadowEmbedding(
            db,
            projectIdentity,
            shadowConfig,
            "/tmp/shadow-same-identity-rearm",
        );

        expect(first).not.toBeNull();
        expect(rearmed).not.toBeNull();
        expect(rearmed!.generation).toBeGreaterThan(first!.generation);
    });

    it("does not dispose a shadow provider that is the same instance as the primary", async () => {
        const shared = new FakeEmbeddingProvider("shared");
        _setTestProviderFactoryForProject(() => shared);
        const db = useTempDb();
        const projectIdentity = "git:shared-shadow-provider";
        const shadowConfig = {
            provider: "synapse",
            model: "synapse-model",
            synapse_fingerprint: "fp-shared",
        } as unknown as EmbeddingConfig;
        registerProjectEmbedding(
            db,
            projectIdentity,
            shadowConfig,
            { memoryEnabled: true, gitCommitEnabled: false },
            "/tmp/shared-shadow-provider",
        );
        // Primary constructs lazily; embed once so both lanes hold `shared`.
        await embedTextForProject(projectIdentity, "prime the shared instance");
        registerProjectShadowEmbedding(
            db,
            projectIdentity,
            shadowConfig,
            "/tmp/shared-shadow-provider",
        );
        expect(getShadowEmbeddingMeasurementCohort(projectIdentity)?.fingerprint).toBe("fp-shared");

        unregisterProjectShadowEmbedding(projectIdentity);

        expect(shared.disposed).toBe(false);
        expect(getShadowEmbeddingMeasurementCohort(projectIdentity)).toBeNull();
        expect(getProjectEmbeddingSnapshot(projectIdentity)?.provider).toBe("synapse");
    });
});
