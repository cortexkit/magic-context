import { createHash, randomUUID } from "node:crypto";

import type { EmbeddingConfig } from "../../config/schema/magic-context";
import { DEFAULT_LOCAL_EMBEDDING_MODEL } from "../../config/schema/magic-context";
import {
    activeEmbeddingSessions,
    embedPauseBySession,
} from "../../hooks/magic-context/embed-session-state";
import { setBootQuietPeriodForTests } from "../../plugin/boot-quiet";
import { drainBackgroundBatches } from "../../shared/background-batch-drain";
import { isEmbeddingHostBusy } from "../../shared/embedding-activity";
import { log } from "../../shared/logger";
import type { Database, Statement as PreparedStatement } from "../../shared/sqlite";
import { isTransientSqliteError, withSqliteBackgroundWriter } from "../../shared/sqlite";
import { logSlowWriteTransaction } from "../../shared/write-transaction-timing";
import { createChunkEmbeddingWriter } from "./chunk-embedding-writer";
import {
    type ChunkScopeRepairRevision,
    readChunkScopeRepairRevision,
} from "./chunk-scope-repair-revision";
import {
    buildCanonicalChunkTextFromFts,
    buildCompartmentSummaryFallbackText,
    type CompartmentChunkBackfillCandidate,
    chunkCanonicalText,
    chunkEmbeddingWindowsAreCurrent,
    chunkWindowSourceKey,
    countSessionCompartmentEmbedCoverage,
    countSessionCompartmentEmbedCoveragePolite,
    countUnembeddedSessionCompartmentsPolite,
    loadUnembeddedCompartmentChunkCandidatesPolite,
    loadUnembeddedSessionChunkCandidatesPolite,
    loadUnembeddedShadowChunkCandidates,
    normalizeCompartmentChunkMaxInputTokens,
    recordChunkEmbedBackoff,
    replaceCompartmentChunkEmbeddings,
    type SaveCompartmentChunkEmbeddingInput,
} from "./compartment-chunk-embedding";
import {
    countEmbeddedCommits,
    loadUnembeddedCommits,
    saveCommitEmbedding,
} from "./git-commits/storage-git-commit-embeddings";
import { getCommitCount } from "./git-commits/storage-git-commits";
import {
    acquireGitSweepLease,
    releaseGitSweepLease,
    renewGitSweepLease,
} from "./git-commits/sweep-coordinator";
import { invalidateProject } from "./memory/embedding-cache";
import { dominantEmbeddingFailure, type EmbeddingFailure } from "./memory/embedding-failure";
import { getEmbeddingProviderIdentity } from "./memory/embedding-identity";
import { LocalEmbeddingProvider } from "./memory/embedding-local";
import { OpenAICompatibleEmbeddingProvider } from "./memory/embedding-openai";
import type { EmbeddingProvider, EmbeddingPurpose } from "./memory/embedding-provider";
import {
    getSynapseBatchRequestKey,
    isSynapseEmbeddingTruncated,
    isSynapseMaxTokens,
    SYNAPSE_DEFAULT_MODEL,
    SynapseEmbeddingProvider,
    type SynapseLaneDescriptor,
} from "./memory/embedding-synapse";
import {
    getCachedLocalEmbeddingPooling,
    logLocalEmbeddingPoolingDecisionOnce,
    logLocalEmbeddingPoolingUnavailableOnce,
} from "./memory/local-embedding-pooling";
import {
    EMBEDDABLE_MEMORIES_FOR_PROJECT,
    getMemoryEmbedCoverage,
    saveEmbeddingIfHashMatches,
} from "./memory/storage-memory-embeddings";
import {
    findMisScopedCompartmentChunkEmbeddingIdsForProject,
    recordSessionProjectIdentity,
    repairMisScopedCompartmentChunkEmbeddingsForProject,
} from "./session-project-storage";
import {
    describeShadowBackfillWriteRefusal,
    listShadowBackfillStalls,
    type PersistedShadowBackfillState,
    parsePersistedShadowBackfillState,
    type ShadowBackfillStall,
    type ShadowBackfillStopReason,
    type ShadowBackfillWriteRefusalReason,
    type ShadowScope,
} from "./shadow-backfill-state";
import {
    beginSynapseBatchLedger,
    finishSynapseBatchLedger,
    pruneSynapseBatchLedgerForProject,
} from "./storage-embedding-measurements";

export {
    describeShadowBackfillWriteRefusal,
    formatShadowBackfillStall,
    listShadowBackfillStalls,
    type ShadowBackfillStall,
    type ShadowBackfillStopReason,
    type ShadowBackfillWriteRefusalReason,
} from "./shadow-backfill-state";

const OFF_PROVIDER_IDENTITY = "embedding-provider:off";
const SWEEP_MAX_WALL_CLOCK_MS = 10 * 60 * 1000;
const SWEEP_MAX_CONSECUTIVE_EMPTY = 3;
// Backlog-drain caps for the commit-embedding path. The drain loops within one
// held coordinator lease so a large backlog (e.g. a 2000-commit repo that was
// indexed before embeddings were enabled) clears in a few ticks instead of
// crawling one batch per tick. Bounded per sweep so one project can't starve
// the others or pin the provider indefinitely.
const COMMIT_DRAIN_BATCH_SIZE = 16;
const COMMIT_DRAIN_MAX_PER_SWEEP = 500;
const CHUNK_DRAIN_BATCH_SIZE = 8;
const CHUNK_DRAIN_MAX_PER_SWEEP = CHUNK_DRAIN_BATCH_SIZE;
const EMBEDDING_IDENTITY_REFRESH_MS = 24 * 60 * 60 * 1000;
const EMBEDDING_IDENTITY_GC_GRACE_MS = 14 * 24 * 60 * 60 * 1000;
const STALE_EMBEDDING_GC_BATCH_SIZE = 25;
// Hard cap on embedding-window texts sent in ONE provider call. Deliberately
// SMALL: a local embedding endpoint (LMStudio/Ollama) runs one forward pass per
// input, so batching many max_input_tokens-sized windows into a single request
// makes that request too slow to finish inside the HTTP timeout (the dominant
// failure was 16 windows/call timing out at 30s on a local 4B model) — or large
// enough to 400. With each window already ≤ max_input_tokens, capping windows
// per call also caps tokens per call, so a small value keeps every request fast.
// More round-trips, but each completes; far better than oversized calls that
// time out and stall the drain. Compartments are never split across calls; a
// compartment with more windows than this still embeds as its own over-cap call.
const MAX_WINDOWS_PER_EMBED_CALL = 2;
// Session backfill (/ctx-embed) holds the coordinator lease for an unbounded
// run, so it must renew before the TTL lapses (mirrors the git sweep).
const SESSION_EMBED_LEASE_RENEWAL_MS = 60 * 1000;
// Resilience for the session drain. The provider NEVER throws (it returns null /
// all-null vectors and owns its own HTTP circuit breaker), so "retry" here is the
// drain's stop policy, not HTTP retry:
//   - EMBED_SLICE_RETRY_*: re-attempt a single provider call a few times with
//     backoff when it comes back with no usable vectors (a transient blip before
//     the provider's own breaker trips). Cheap insurance for same-run completion.
//   - MAX_CONSECUTIVE_FAILED_BATCHES: a compartment that still won't embed after
//     retries is recorded as failed, EXCLUDED so the oldest-first cursor advances
//     past it (retried on a future run, not persisted as permanent skip), and the
//     drain CONTINUES. Only after this many consecutive all-failed batches do we
//     stop — that's a provider that's actually down, and hammering 800
//     compartments against a dead endpoint helps no one.
const EMBED_SLICE_RETRY_ATTEMPTS = 3;
const EMBED_SLICE_RETRY_BASE_MS = 250;
// If a single failed provider call took at least this long, treat it as a
// timeout (not a transient blip) and do NOT retry it — re-sending the same
// payload would just burn another full timeout. A healthy small call (≤2
// windows) returns in a few seconds, well under this.
const EMBED_SLOW_FAILURE_NO_RETRY_MS = 10_000;
const MAX_CONSECUTIVE_FAILED_BATCHES = 3;

export interface EmbeddingFeatures {
    memoryEnabled: boolean;
    gitCommitEnabled: boolean;
}

export interface ProjectEmbeddingRegistrationSnapshot {
    projectIdentity: string;
    sourceDirectory: string;
    providerIdentity: string;
    runtimeFingerprint: string;
    generation: number;
    features: EmbeddingFeatures;
    /** Short user-facing cause when an untrusted config forced observation mode. */
    memoryDisabledReason?: string;
    /** Memory embeddings are on: a provider is configured and `memory.enabled`
     *  is not false. Gates only memory rows, never session history. */
    enabled: boolean;
    /** History (compartment chunk) embeddings are on. Needs only a provider
     *  that is configured and not `off`; `memory.enabled` does not affect it. */
    historyEnabled: boolean;
    gitCommitEnabled: boolean;
    modelId: string;
    chunkModelId: string;
    /** Friendly configured model name (e.g. "text-embedding-qwen3-embedding-4b"),
     *  for user-facing status. "off" when no provider / observation mode. */
    model: string;
    /** Configured provider kind (e.g. "openai-compatible", "local", "ollama"). */
    provider: string;
    /** Live Synapse lane capabilities, when this registration uses Synapse. */
    synapseDescriptor?: SynapseLaneDescriptor;
}

interface ProjectEmbeddingRegistration {
    memoryDisabledReason?: string;
    projectIdentity: string;
    sourceDirectory: string;
    config: EmbeddingConfig;
    providerIdentity: string;
    runtimeFingerprint: string;
    provider: EmbeddingProvider | null;
    generation: number;
    searchBackfillAfterId?: number;
    features: EmbeddingFeatures;
    modelId: string;
    chunkModelId: string;
    observationMode: boolean;
}

interface UnembeddedMemoryRow {
    id: number;
    content: string;
    normalized_hash: string;
}

type EmbeddingIdentityScope = "memory" | "commit" | "chunk";

interface StaleIdentityRow {
    modelId: string;
}

const projectRegistrations = new Map<string, ProjectEmbeddingRegistration>();
const projectContextUsers = new Map<string, number>();

/** Keep embedding registrations active until the last context using this project is disposed. */
export function retainProjectEmbedding(projectIdentity: string): () => void {
    projectContextUsers.set(projectIdentity, (projectContextUsers.get(projectIdentity) ?? 0) + 1);
    let released = false;
    return () => {
        if (released) return;
        released = true;
        const remaining = (projectContextUsers.get(projectIdentity) ?? 1) - 1;
        if (remaining > 0) {
            projectContextUsers.set(projectIdentity, remaining);
        } else {
            projectContextUsers.delete(projectIdentity);
            // OpenCode 2 runs under Bun, where stopping the embedding worker does not
            // abort the process, so its reload does not wait for the disposal.
            void unregisterProjectEmbedding(projectIdentity);
        }
    };
}

interface ShadowEmbeddingRegistration {
    projectIdentity: string;
    sourceDirectory: string;
    config: EmbeddingConfig;
    provider: EmbeddingProvider;
    providerIdentity: string;
    modelId: string;
    chunkModelId: string;
    generation: number;
}

interface ShadowQueueItem {
    projectIdentity: string;
    scope: ShadowScope;
    ids: string[];
    historical?: true;
    excludedBy?: DeferredShadowScope;
}

const shadowRegistrations = new Map<string, ShadowEmbeddingRegistration>();
const shadowQueue: ShadowQueueItem[] = [];
let shadowWorker: Promise<void> | null = null;
// A slow provider can hold the worker. Keep at most 4,096 waiting IDs (64 entries of 64 IDs).
const SHADOW_MAX_QUEUED_ENTRIES = 64;
const SHADOW_MAX_ITEMS_PER_TICK = 64;
const SHADOW_MAX_BYTES_PER_TICK = 512 * 1024;
const SHADOW_MAX_WALL_CLOCK_MS = 2_000;
// During a stall, a scope can make up to two automatic retry calls in 60 seconds:
// one deferred batch and one overflow scan batch. A reply that leaves IDs unwritten
// sets a one-hour wait. A budget refusal uses its expiry.
const SHADOW_DEFERRED_RETRY_INTERVAL_MS = 60_000;
// Keep at most one full queue of IDs for each deferred scope before using the historical scan.
// Beyond this limit, a historical batch that never succeeds can block later spill rows.
const SHADOW_MAX_DEFERRED_IDS = SHADOW_MAX_QUEUED_ENTRIES * SHADOW_MAX_ITEMS_PER_TICK;
const SHADOW_RESUBMIT_WINDOW_MS = 60 * 60 * 1000;
const SHADOW_BACKFILL_PROVENANCE_KEY = "_magicContextShadowBackfill";

/**
 * Shadow scopes that still owe a historical backfill for a project. A Synapse
 * fingerprint rotation gives the shadow lane a brand-new modelId, so every row
 * the primary lane already embedded lacks a counterpart under the new identity.
 * Rather than dump the whole corpus into one transaction we mark the affected
 * scopes here and let the shadow worker drain them a bounded chunk per tick
 * (see pumpShadowBackfill). A scope drops out once its missing set is empty.
 */
const pendingShadowBackfills = new Map<string, Set<ShadowScope>>();
interface DeferredShadowScope {
    projectIdentity: string;
    scope: ShadowScope;
    ids: Set<string>;
    scanNeeded: boolean;
    scanActive?: boolean;
    scanParked?: boolean;
    spillStallLogged?: boolean;
    timer?: ReturnType<typeof setTimeout>;
    wakeAfterFlush?: boolean;
}
const deferredShadowScopes = new Map<string, DeferredShadowScope>();
let activeShadowFlushes = 0;
/**
 * Last missing-id batch enqueued per `${projectIdentity}:${scope}`. Used as a
 * stall guard: if a pump produces the exact same id set as the previous one,
 * nothing was written in between (the embeds are failing), so we stop
 * re-enqueueing that scope instead of hot-looping the worker against a provider
 * that cannot succeed. Any real progress changes the set and clears the stall.
 */
const shadowBackfillLastIds = new Map<string, string>();
/** Why a (project:scope) backfill stopped: "drained" or "stalled_no_progress". */
const shadowBackfillStopReasons = new Map<string, ShadowBackfillStopReason>();
const shadowBackfillLastWriteOutcomes = new Map<string, ShadowBackfillWriteOutcome>();
let shadowBackfillNow = (): number => Date.now();

interface ShadowBackfillWriteOutcome {
    writes: number;
    writtenIds?: string[];
    retryAt?: number;
    refusalReason?: ShadowBackfillWriteRefusalReason;
}

/** Stop reason for a scope's last backfill retirement, for status surfaces. */
export function getShadowBackfillStopReason(
    projectIdentity: string,
    scope: "memory" | "commit" | "chunk",
): ShadowBackfillStopReason | undefined {
    return shadowBackfillStopReasons.get(`${projectIdentity}:${scope}`);
}

const loadUnembeddedMemoriesStatements = new WeakMap<Database, PreparedStatement>();
const upsertActiveIdentityStatements = new WeakMap<Database, PreparedStatement>();
const backfillActiveIdentityStatements = new Map<
    EmbeddingIdentityScope,
    WeakMap<Database, PreparedStatement>
>();
const staleIdentityStatements = new Map<
    EmbeddingIdentityScope,
    WeakMap<Database, PreparedStatement>
>();
const deleteActiveIdentityStatements = new WeakMap<Database, PreparedStatement>();
let globalRegistrationGeneration = 0;

/**
 * Projects whose most-recent config load was untrusted (parse/IO error, legacy
 * config unmigrated, or an embedding-affecting substitution/recovery failure).
 * While a project is latched here we keep serving its last-known-good provider
 * for reads/writes but SUPPRESS the destructive stale-identity GC — a degraded
 * load must never delete embedding rows off a config we don't trust. The latch
 * clears the next time a trusted config successfully registers the project.
 */
const untrustedLoadProjects = new Set<string>();

/** Latch a project as currently loaded from an untrusted config (suppresses GC). */
export function markProjectLoadUntrusted(projectIdentity: string): void {
    untrustedLoadProjects.add(projectIdentity);
}
let projectSweepInProgress = false;
let testProviderFactory: ((config: EmbeddingConfig) => EmbeddingProvider | null) | null = null;

export class TestProviderFactoryRequiredError extends Error {
    constructor() {
        super(
            "test constructed a network-capable embedding provider without a test factory — install _setTestProviderFactoryForProject or set embedding.provider off in the fixture",
        );
        this.name = "TestProviderFactoryRequiredError";
    }
}

function synapseDescriptorFromConfig(config: EmbeddingConfig): SynapseLaneDescriptor | undefined {
    const raw = config as unknown as Record<string, unknown>;
    const candidate = raw.synapse_descriptor;
    if (!candidate || typeof candidate !== "object" || Array.isArray(candidate)) return undefined;
    const descriptor = candidate as Partial<SynapseLaneDescriptor>;
    if (
        typeof descriptor.lane !== "string" ||
        descriptor.lane.length === 0 ||
        !isSynapseMaxTokens(descriptor.max_tokens) ||
        typeof descriptor.max_tokens_source !== "string" ||
        typeof descriptor.warm !== "boolean"
    ) {
        return undefined;
    }
    return descriptor as SynapseLaneDescriptor;
}

function synapseConfigFields(config: EmbeddingConfig): {
    model?: string;
    fingerprint?: string;
    tableEpoch?: number;
    dims?: number;
    provenance?: unknown;
    descriptor?: SynapseLaneDescriptor;
} {
    const raw = config as unknown as Record<string, unknown>;
    const descriptor = synapseDescriptorFromConfig(config);
    const rawProvenance = raw.synapse_provenance;
    const provenance = descriptor
        ? {
              ...(rawProvenance &&
              typeof rawProvenance === "object" &&
              !Array.isArray(rawProvenance)
                  ? (rawProvenance as Record<string, unknown>)
                  : rawProvenance === undefined
                    ? {}
                    : { synapse_provenance: rawProvenance }),
              capability_descriptor: descriptor,
          }
        : rawProvenance;
    return {
        ...(typeof raw.model === "string" ? { model: raw.model } : {}),
        ...(typeof raw.synapse_fingerprint === "string"
            ? { fingerprint: raw.synapse_fingerprint }
            : {}),
        ...(typeof raw.synapse_table_epoch === "number"
            ? { tableEpoch: raw.synapse_table_epoch }
            : {}),
        ...(typeof raw.synapse_dims === "number" ? { dims: raw.synapse_dims } : {}),
        ...(provenance !== undefined ? { provenance } : {}),
        ...(descriptor ? { descriptor } : {}),
    };
}

function parseJsonRecord(value: string): Record<string, unknown> {
    try {
        const parsed = JSON.parse(value) as unknown;
        return typeof parsed === "object" && parsed !== null && !Array.isArray(parsed)
            ? (parsed as Record<string, unknown>)
            : { synapse_provenance: parsed };
    } catch {
        return {};
    }
}

function hasShadowEmbeddingRegistrationsTable(db: Database): boolean {
    return Boolean(
        db
            .prepare(
                "SELECT 1 AS present FROM sqlite_master WHERE type = 'table' AND name = 'shadow_embedding_registrations'",
            )
            .get(),
    );
}

function getPersistedShadowBackfillState(
    db: Database,
    projectIdentity: string,
    scope: ShadowScope,
    modelId: string,
): PersistedShadowBackfillState | undefined {
    if (!hasShadowEmbeddingRegistrationsTable(db)) return undefined;
    const row = db
        .prepare(
            `SELECT provenance_json AS provenanceJson
             FROM shadow_embedding_registrations
             WHERE project_path = ? AND scope = ? AND model_id = ?`,
        )
        .get(projectIdentity, scope, modelId) as { provenanceJson?: string } | undefined;
    return typeof row?.provenanceJson === "string"
        ? parsePersistedShadowBackfillState(row.provenanceJson)
        : undefined;
}

function updatePersistedShadowBackfillState(
    db: Database,
    projectIdentity: string,
    scope: ShadowScope,
    modelId: string,
    update: (state: PersistedShadowBackfillState) => PersistedShadowBackfillState,
): void {
    if (!hasShadowEmbeddingRegistrationsTable(db)) return;
    const row = db
        .prepare(
            `SELECT provenance_json AS provenanceJson
             FROM shadow_embedding_registrations
             WHERE project_path = ? AND scope = ? AND model_id = ?`,
        )
        .get(projectIdentity, scope, modelId) as { provenanceJson?: string } | undefined;
    if (typeof row?.provenanceJson !== "string") return;
    const provenance = parseJsonRecord(row.provenanceJson);
    const current = parsePersistedShadowBackfillState(row.provenanceJson) ?? { version: 1 };
    provenance[SHADOW_BACKFILL_PROVENANCE_KEY] = update(current);
    db.prepare(
        `UPDATE shadow_embedding_registrations
         SET provenance_json = ?
         WHERE project_path = ? AND scope = ? AND model_id = ?`,
    ).run(JSON.stringify(provenance), projectIdentity, scope, modelId);
}

function shadowDescriptorProvenanceJson(
    db: Database,
    projectIdentity: string,
    scope: ShadowScope,
    modelId: string,
    synapseProvenance: unknown,
): string {
    const provenance: Record<string, unknown> =
        typeof synapseProvenance === "object" &&
        synapseProvenance !== null &&
        !Array.isArray(synapseProvenance)
            ? { ...(synapseProvenance as Record<string, unknown>) }
            : synapseProvenance === undefined
              ? {}
              : { synapse_provenance: synapseProvenance };
    const existing = getPersistedShadowBackfillState(db, projectIdentity, scope, modelId);
    if (existing) provenance[SHADOW_BACKFILL_PROVENANCE_KEY] = existing;
    return JSON.stringify(provenance);
}

function persistPrimaryDescriptor(db: Database, registration: ProjectEmbeddingRegistration): void {
    const descriptorTable = db
        .prepare(
            "SELECT 1 AS present FROM sqlite_master WHERE type = 'table' AND name = 'embedding_registrations'",
        )
        .get();
    if (!descriptorTable) return;
    const fields = synapseConfigFields(registration.config);
    db.prepare(
        `INSERT INTO embedding_registrations
            (project_path, provider_identity, model_id, chunk_model_id, fingerprint, table_epoch, dims, provenance_json, generation, updated_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT(project_path) DO UPDATE SET
            provider_identity = excluded.provider_identity,
            model_id = excluded.model_id,
            chunk_model_id = excluded.chunk_model_id,
            fingerprint = excluded.fingerprint,
            table_epoch = excluded.table_epoch,
            dims = excluded.dims,
            provenance_json = excluded.provenance_json,
            generation = excluded.generation,
            updated_at = excluded.updated_at`,
    ).run(
        registration.projectIdentity,
        registration.providerIdentity,
        registration.modelId,
        registration.chunkModelId,
        fields.fingerprint ?? "",
        fields.tableEpoch ?? 0,
        fields.dims ?? 0,
        JSON.stringify(fields.provenance ?? {}),
        registration.generation,
        Date.now(),
    );
}

function persistShadowDescriptor(db: Database, registration: ShadowEmbeddingRegistration): void {
    const descriptorTable = db
        .prepare(
            "SELECT 1 AS present FROM sqlite_master WHERE type = 'table' AND name = 'shadow_embedding_registrations'",
        )
        .get();
    if (!descriptorTable) return;
    const fields = synapseConfigFields(registration.config);
    const now = Date.now();
    db.prepare(
        `INSERT INTO shadow_embedding_registrations
            (project_path, scope, model_id, generation, fingerprint, table_epoch, dims, provenance_json, updated_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT(project_path, scope, model_id) DO UPDATE SET
            generation = excluded.generation,
            fingerprint = excluded.fingerprint,
            table_epoch = excluded.table_epoch,
            dims = excluded.dims,
            provenance_json = excluded.provenance_json,
            updated_at = excluded.updated_at`,
    ).run(
        registration.projectIdentity,
        "memory",
        registration.modelId,
        registration.generation,
        fields.fingerprint ?? "",
        fields.tableEpoch ?? 0,
        fields.dims ?? 0,
        shadowDescriptorProvenanceJson(
            db,
            registration.projectIdentity,
            "memory",
            registration.modelId,
            fields.provenance,
        ),
        now,
    );
    db.prepare(
        `INSERT INTO shadow_embedding_registrations
            (project_path, scope, model_id, generation, fingerprint, table_epoch, dims, provenance_json, updated_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT(project_path, scope, model_id) DO UPDATE SET
            generation = excluded.generation,
            fingerprint = excluded.fingerprint,
            table_epoch = excluded.table_epoch,
            dims = excluded.dims,
            provenance_json = excluded.provenance_json,
            updated_at = excluded.updated_at`,
    ).run(
        registration.projectIdentity,
        "commit",
        registration.modelId,
        registration.generation,
        fields.fingerprint ?? "",
        fields.tableEpoch ?? 0,
        fields.dims ?? 0,
        shadowDescriptorProvenanceJson(
            db,
            registration.projectIdentity,
            "commit",
            registration.modelId,
            fields.provenance,
        ),
        now,
    );
    db.prepare(
        `INSERT INTO shadow_embedding_registrations
            (project_path, scope, model_id, generation, fingerprint, table_epoch, dims, provenance_json, updated_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT(project_path, scope, model_id) DO UPDATE SET
            generation = excluded.generation,
            fingerprint = excluded.fingerprint,
            table_epoch = excluded.table_epoch,
            dims = excluded.dims,
            provenance_json = excluded.provenance_json,
            updated_at = excluded.updated_at`,
    ).run(
        registration.projectIdentity,
        "chunk",
        registration.chunkModelId,
        registration.generation,
        fields.fingerprint ?? "",
        fields.tableEpoch ?? 0,
        fields.dims ?? 0,
        shadowDescriptorProvenanceJson(
            db,
            registration.projectIdentity,
            "chunk",
            registration.chunkModelId,
            fields.provenance,
        ),
        now,
    );
}

function resolveEmbeddingConfig(config?: EmbeddingConfig): EmbeddingConfig {
    if (!config || config.provider === "local") {
        return {
            provider: "local",
            model: config?.model?.trim() || DEFAULT_LOCAL_EMBEDDING_MODEL,
            local_runtime: config?.local_runtime ?? "auto",
            ...(config?.max_input_tokens
                ? {
                      max_input_tokens: normalizeCompartmentChunkMaxInputTokens(
                          config.max_input_tokens,
                      ),
                  }
                : {}),
            // local_dtype is spread CONDITIONALLY to preserve the byte-identical
            // default identity when unset (mirrors the schema transform). Only
            // a user-configured dtype survives normalization and reaches the
            // provider + identity hash. See issue #259.
            ...(config?.local_dtype ? { local_dtype: config.local_dtype } : {}),
        };
    }

    if (config.provider === "openai-compatible") {
        const apiKey = config.api_key?.trim();
        const inputType = config.input_type?.trim();
        const queryInputType = config.query_input_type?.trim();
        const truncate = config.truncate?.trim();
        return {
            provider: "openai-compatible",
            model: config.model.trim(),
            endpoint: config.endpoint.trim(),
            ...(apiKey ? { api_key: apiKey } : {}),
            // Preserve provider-specific request fields (NVIDIA NIM input_type;
            // truncate). They must survive normalization so (a) they reach the
            // provider request body and (b) a change to either is part of the
            // config identity hash → a real config change correctly wipes stale
            // vectors. query_input_type shapes per-call requests only and is
            // intentionally omitted from identity (stored vectors use passage).
            ...(inputType ? { input_type: inputType } : {}),
            ...(queryInputType ? { query_input_type: queryInputType } : {}),
            ...(config.query_instruction !== undefined
                ? { query_instruction: config.query_instruction }
                : {}),
            ...(config.document_prefix !== undefined
                ? { document_prefix: config.document_prefix }
                : {}),
            ...(truncate ? { truncate } : {}),
            // Requested output width (Matryoshka models): part of the vector
            // space, so it must reach both the provider body and identity.
            ...(config.dimensions ? { dimensions: config.dimensions } : {}),
            ...(config.max_input_tokens
                ? {
                      max_input_tokens: normalizeCompartmentChunkMaxInputTokens(
                          config.max_input_tokens,
                      ),
                  }
                : {}),
        };
    }

    if (config.provider === "off") {
        return { provider: "off" };
    }

    if (config.provider === "synapse") {
        const synapse = config as EmbeddingConfig & {
            model?: string;
            max_input_tokens?: number;
            synapse_connection_file?: string;
            synapse_fingerprint?: string;
            synapse_table_epoch?: number;
            synapse_dims?: number;
            synapse_recommended_batch?: number;
            synapse_recommended_token_budget?: number;
            synapse_descriptor?: SynapseLaneDescriptor;
            synapse_provenance?: unknown;
        };
        const descriptor = synapseDescriptorFromConfig(config);
        return {
            provider: "synapse",
            model: synapse.model?.trim() || "gte-modernbert-base-f16",
            max_input_tokens: normalizeCompartmentChunkMaxInputTokens(
                descriptor?.max_tokens ?? synapse.max_input_tokens,
            ),
            ...(synapse.synapse_connection_file
                ? { synapse_connection_file: synapse.synapse_connection_file }
                : {}),
            ...(synapse.synapse_fingerprint
                ? { synapse_fingerprint: synapse.synapse_fingerprint }
                : {}),
            ...(typeof synapse.synapse_table_epoch === "number"
                ? { synapse_table_epoch: synapse.synapse_table_epoch }
                : {}),
            ...(typeof synapse.synapse_dims === "number"
                ? { synapse_dims: synapse.synapse_dims }
                : {}),
            ...(typeof synapse.synapse_recommended_batch === "number"
                ? { synapse_recommended_batch: synapse.synapse_recommended_batch }
                : {}),
            ...(typeof synapse.synapse_recommended_token_budget === "number"
                ? {
                      synapse_recommended_token_budget: synapse.synapse_recommended_token_budget,
                  }
                : {}),
            ...(descriptor ? { synapse_descriptor: descriptor } : {}),
            ...(synapse.synapse_provenance !== undefined
                ? { synapse_provenance: synapse.synapse_provenance }
                : {}),
        } as EmbeddingConfig;
    }

    throw new Error("Unknown embedding provider");
}

function createProvider(
    config: EmbeddingConfig,
    context?: { projectRoot: string; session: string },
): EmbeddingProvider | null {
    // `off` is an intentional no-provider configuration, including in tests.
    if (config.provider === "off") {
        return null;
    }

    if (testProviderFactory) {
        return testProviderFactory(config);
    }

    // The preload sets this process-only marker for every Bun test that wires
    // Magic Context's test isolation. A factory makes provider construction
    // explicit so a fixture can never silently use a live endpoint or model.
    if (process.env.MAGIC_CONTEXT_TEST_DATA_DIR?.trim()) {
        throw new TestProviderFactoryRequiredError();
    }

    if (config.provider === "openai-compatible") {
        return new OpenAICompatibleEmbeddingProvider({
            endpoint: config.endpoint,
            model: config.model,
            apiKey: config.api_key,
            inputType: config.input_type,
            queryInputType: config.query_input_type,
            queryInstruction: config.query_instruction,
            documentPrefix: config.document_prefix,
            truncate: config.truncate,
            dimensions: config.dimensions,
            maxInputTokens: config.max_input_tokens,
        });
    }

    if (config.provider === "local") {
        return new LocalEmbeddingProvider(
            config.model,
            config.max_input_tokens,
            config.local_dtype,
            config.local_runtime,
        );
    }

    if (config.provider === "synapse") {
        const synapse = config as EmbeddingConfig & {
            model?: string;
            max_input_tokens?: number;
            synapse_connection_file?: string;
            synapse_fingerprint?: string;
            synapse_table_epoch?: number;
            synapse_dims?: number;
            synapse_recommended_batch?: number;
            synapse_recommended_token_budget?: number;
            synapse_descriptor?: SynapseLaneDescriptor;
            synapse_provenance?: unknown;
        };
        return new SynapseEmbeddingProvider({
            connectionFile: synapse.synapse_connection_file ?? "",
            projectRoot: context?.projectRoot ?? "",
            session: context?.session ?? "embedding",
            model: synapse.model,
            fingerprint: synapse.synapse_fingerprint,
            tableEpoch: synapse.synapse_table_epoch,
            dims: synapse.synapse_dims,
            recommendedBatch: synapse.synapse_recommended_batch,
            recommendedTokenBudget: synapse.synapse_recommended_token_budget,
            descriptor: synapse.synapse_descriptor,
            provenance: synapse.synapse_provenance,
        });
    }

    throw new Error("Unknown embedding provider");
}

function stableStringify(value: unknown): string {
    if (Array.isArray(value)) {
        return `[${value.map((entry) => stableStringify(entry)).join(",")}]`;
    }
    if (value && typeof value === "object") {
        const entries = Object.entries(value as Record<string, unknown>).sort(([a], [b]) =>
            a.localeCompare(b),
        );
        return `{${entries.map(([key, entry]) => `${JSON.stringify(key)}:${stableStringify(entry)}`).join(",")}}`;
    }
    return JSON.stringify(value);
}

function sha256Prefix(value: string, length = 16): string {
    return createHash("sha256").update(value).digest("hex").slice(0, length);
}

export function contentSha256(value: string): string {
    return createHash("sha256").update(value).digest("hex");
}

function getRuntimeFingerprint(config: EmbeddingConfig): string {
    if (config.provider === "off") {
        return OFF_PROVIDER_IDENTITY;
    }
    return `${getEmbeddingProviderIdentity(config)}:${sha256Prefix(stableStringify(config))}`;
}

function getChunkEmbeddingModelId(config: EmbeddingConfig, providerIdentity: string): string {
    if (config.provider === "off") {
        return OFF_PROVIDER_IDENTITY;
    }
    // Chunk vectors depend on the provider vector space AND the exact windowing
    // contract used to derive chunk text. Memory/commit vectors intentionally use
    // only providerIdentity so a chunk-window change does not wipe unrelated stores.
    const chunkIdentity = {
        providerIdentity,
        // v2: windowing targets CHUNK_WINDOW_SAFETY_RATIO * max_input_tokens
        // instead of the raw ceiling, so boundaries shifted — bump to re-embed.
        chunkerVersion: 2,
        maxInputTokens: normalizeCompartmentChunkMaxInputTokens(
            "max_input_tokens" in config ? config.max_input_tokens : undefined,
        ),
        truncate: config.provider === "openai-compatible" ? (config.truncate ?? "") : "",
    };
    return `${providerIdentity}:chunk:${sha256Prefix(stableStringify(chunkIdentity))}`;
}

function sameFeatures(a: EmbeddingFeatures, b: EmbeddingFeatures): boolean {
    return a.memoryEnabled === b.memoryEnabled && a.gitCommitEnabled === b.gitCommitEnabled;
}

function snapshotFor(
    registration: ProjectEmbeddingRegistration,
): ProjectEmbeddingRegistrationSnapshot {
    const providerIsOn = registration.providerIdentity !== OFF_PROVIDER_IDENTITY;
    const historyEnabled = !registration.observationMode && providerIsOn;
    const enabled = historyEnabled && registration.features.memoryEnabled;
    const gitCommitEnabled =
        !registration.observationMode && providerIsOn && registration.features.gitCommitEnabled;
    const configuredModel =
        "model" in registration.config && typeof registration.config.model === "string"
            ? registration.config.model.trim()
            : "";
    const synapseDescriptor =
        !registration.observationMode && registration.config.provider === "synapse"
            ? synapseDescriptorFromConfig(registration.config)
            : undefined;
    return {
        projectIdentity: registration.projectIdentity,
        sourceDirectory: registration.sourceDirectory,
        providerIdentity: registration.providerIdentity,
        runtimeFingerprint: registration.runtimeFingerprint,
        generation: registration.generation,
        features: { ...registration.features },
        ...(registration.memoryDisabledReason
            ? { memoryDisabledReason: registration.memoryDisabledReason }
            : {}),
        enabled,
        historyEnabled,
        gitCommitEnabled,
        modelId: registration.observationMode || !providerIsOn ? "off" : registration.modelId,
        chunkModelId:
            registration.observationMode || !providerIsOn ? "off" : registration.chunkModelId,
        model:
            registration.observationMode || !providerIsOn
                ? "off"
                : configuredModel
                  ? configuredModel
                  : registration.modelId,
        provider:
            registration.observationMode || !providerIsOn
                ? "off"
                : (registration.config.provider ?? "local"),
        ...(synapseDescriptor ? { synapseDescriptor } : {}),
    };
}

/**
 * Provider disposals that have started and not yet settled, whoever started
 * them. A provider retired by a configuration or model change, observation
 * mode, or a replaced or removed shadow-embedding registration is no longer
 * reachable from any registration, but its local worker may still be inside a
 * native inference; a host about to exit waits for these through
 * `awaitEmbeddingProviderDisposals`.
 */
const pendingProviderDisposals = new Set<Promise<void>>();

/**
 * Start disposing `provider` and return a promise that settles once it is
 * disposed. It never rejects. Callers that need the disposal to finish before
 * the process exits (Pi's session_shutdown) await it; the others need not.
 */
function disposeProvider(provider: EmbeddingProvider | null): Promise<void> {
    if (!provider) return Promise.resolve();
    const disposal = provider
        .dispose()
        .catch((error) => {
            log("[magic-context] embedding provider dispose failed:", error);
        })
        .finally(() => {
            pendingProviderDisposals.delete(disposal);
        });
    pendingProviderDisposals.add(disposal);
    return disposal;
}

/**
 * Settles once every provider disposal started so far, and any started while
 * waiting, has settled. Never rejects.
 */
export async function awaitEmbeddingProviderDisposals(): Promise<void> {
    while (pendingProviderDisposals.size > 0) {
        await Promise.all([...pendingProviderDisposals]);
    }
}

function getUpsertActiveIdentityStatement(db: Database): PreparedStatement {
    let stmt = upsertActiveIdentityStatements.get(db);
    if (!stmt) {
        stmt = db.prepare(
            `INSERT INTO embedding_identity_active (project_path, scope, model_id, last_active_at)
             VALUES (?, ?, ?, ?)
             ON CONFLICT(project_path, scope, model_id) DO UPDATE SET
                  last_active_at = excluded.last_active_at
             WHERE embedding_identity_active.last_active_at <=
                  excluded.last_active_at - ${EMBEDDING_IDENTITY_REFRESH_MS}`,
        );
        upsertActiveIdentityStatements.set(db, stmt);
    }
    return stmt;
}

function statementMapFor<T extends string>(
    maps: Map<T, WeakMap<Database, PreparedStatement>>,
    key: T,
): WeakMap<Database, PreparedStatement> {
    let map = maps.get(key);
    if (!map) {
        map = new WeakMap<Database, PreparedStatement>();
        maps.set(key, map);
    }
    return map;
}

function getBackfillActiveIdentityStatement(
    db: Database,
    scope: EmbeddingIdentityScope,
): PreparedStatement {
    const map = statementMapFor(backfillActiveIdentityStatements, scope);
    let stmt = map.get(db);
    if (!stmt) {
        const selectByScope: Record<EmbeddingIdentityScope, string> = {
            memory: `SELECT DISTINCT e.model_id AS model_id
                     FROM memory_embeddings e
                     JOIN memories m ON m.id = e.memory_id
                     WHERE m.project_path = ?`,
            commit: `SELECT DISTINCT e.model_id AS model_id
                     FROM git_commit_embeddings e
                     JOIN git_commits c ON c.sha = e.sha
                     WHERE c.project_path = ?`,
            chunk: `SELECT DISTINCT e.model_id AS model_id
                    FROM compartment_chunk_embeddings e
                    WHERE e.project_path = ?`,
        };
        stmt = db.prepare(
            `SELECT model_id FROM (${selectByScope[scope]}) legacy
             WHERE model_id IS NOT NULL AND NOT EXISTS (
                 SELECT 1 FROM embedding_identity_active active
                 WHERE active.project_path = ? AND active.scope = ?
                   AND active.model_id = legacy.model_id
             ) LIMIT 25`,
        );
        map.set(db, stmt);
    }
    return stmt;
}

function recordScopeActiveIdentity(
    db: Database,
    projectIdentity: string,
    scope: EmbeddingIdentityScope,
    modelId: string,
    now: number,
): void {
    getUpsertActiveIdentityStatement(db).run(projectIdentity, scope, modelId, now);
}

function refreshActiveEmbeddingIdentities(
    db: Database,
    projectIdentity: string,
    due: Array<{ scope: EmbeddingIdentityScope; model: string }>,
    now: number,
): boolean {
    if (due.length === 0) return false;
    try {
        // Check the cutoff again under the write lock: another host may have refreshed it.
        return withSqliteBackgroundWriter(
            () =>
                db
                    .prepare(
                        `UPDATE embedding_identity_active SET last_active_at = ?
                         WHERE project_path = ? AND last_active_at <= ?
                           AND (scope, model_id) IN (VALUES ${due.map(() => "(?, ?)").join(", ")})`,
                    )
                    .run(
                        now,
                        projectIdentity,
                        now - EMBEDDING_IDENTITY_REFRESH_MS,
                        ...due.flatMap(({ scope, model }) => [scope, model]),
                    ).changes > 0,
        );
    } catch (error) {
        if (isTransientSqliteError(error)) return false;
        throw error;
    }
}

const legacyDiscoveryComplete = new WeakMap<Database, Set<string>>();
const CHUNK_SCOPE_REPAIR_INTERVAL_MS = 15 * 60 * 1000;
const chunkScopeRepairComplete = new WeakMap<
    Database,
    Map<string, { revision: ChunkScopeRepairRevision; completedAt: number }>
>();
let chunkScopeRepairNow = () => performance.now();

function recordActiveEmbeddingIdentity(
    db: Database,
    projectIdentity: string,
    currentProviderIdentity: string,
    currentChunkIdentity: string,
    features: EmbeddingFeatures,
): boolean {
    if (currentProviderIdentity === OFF_PROVIDER_IDENTITY) {
        return false;
    }

    const scopes: Array<[EmbeddingIdentityScope, string]> = [["chunk", currentChunkIdentity]];
    if (features.memoryEnabled) scopes.push(["memory", currentProviderIdentity]);
    if (features.gitCommitEnabled) scopes.push(["commit", currentProviderIdentity]);
    const active = db.prepare(
        "SELECT last_active_at FROM embedding_identity_active WHERE project_path = ? AND scope = ? AND model_id = ?",
    );
    const markers = scopes.map(([scope, model]) => ({
        scope,
        model,
        lastActiveAt: (
            active.get(projectIdentity, scope, model) as { last_active_at: number } | null
        )?.last_active_at,
    }));
    let discovered = legacyDiscoveryComplete.get(db);
    if (!discovered) {
        discovered = new Set();
        legacyDiscoveryComplete.set(db, discovered);
    }
    const discoveryKey = (scope: EmbeddingIdentityScope, model: string) =>
        JSON.stringify([projectIdentity, scope, model]);
    // Once discovery is exhausted, ordinary re-registration only checks keyed
    // markers and project-indexed repairs. A scope counts as exhausted only
    // after its discovery query returned no rows; while the query still returns
    // rows, the scope is queried again on the next registration. The set lives
    // in memory, so a restarted process starts discovery over.
    const legacy = markers
        .filter(
            ({ scope, model, lastActiveAt }) =>
                !discovered.has(discoveryKey(scope, model)) || lastActiveAt === undefined,
        )
        .map(({ scope, model }) => ({
            scope,
            model,
            rows: getBackfillActiveIdentityStatement(db, scope).all(
                projectIdentity,
                projectIdentity,
                scope,
            ) as Array<{ model_id: string }>,
        }));
    const repairKey = JSON.stringify([projectIdentity, currentChunkIdentity]);
    const repairRevision = readChunkScopeRepairRevision(db);
    let completed = chunkScopeRepairComplete.get(db);
    if (!completed) {
        completed = new Map();
        chunkScopeRepairComplete.set(db, completed);
    }
    if (repairRevision === null) completed.clear();
    const previous = completed.get(repairKey);
    // Local scope changes need immediate repair. Inserts and external commits
    // can wait until the next maintenance interval, measured from the scan.
    const canSkipRepair =
        repairRevision !== null &&
        previous !== undefined &&
        previous.revision.binding === repairRevision.binding &&
        previous.revision.schemaVersion === repairRevision.schemaVersion &&
        ((previous.revision.rows === repairRevision.rows &&
            previous.revision.external === repairRevision.external) ||
            chunkScopeRepairNow() - previous.completedAt < CHUNK_SCOPE_REPAIR_INTERVAL_MS);
    const repairIds = canSkipRepair
        ? []
        : findMisScopedCompartmentChunkEmbeddingIdsForProject(db, projectIdentity);
    if (!canSkipRepair) completed.delete(repairKey);
    if (!canSkipRepair && repairIds.length === 0 && repairRevision !== null) {
        if (completed.size >= 256) completed.delete(completed.keys().next().value as string);
        completed.set(repairKey, { revision: repairRevision, completedAt: chunkScopeRepairNow() });
    }
    const now = Date.now();
    if (
        legacy.every(({ rows }) => rows.length === 0) &&
        markers.every(({ lastActiveAt }) => lastActiveAt !== undefined) &&
        repairIds.length === 0
    ) {
        for (const { scope, model } of legacy) discovered.add(discoveryKey(scope, model));
        const due = markers.filter(
            ({ lastActiveAt }) =>
                lastActiveAt !== undefined && lastActiveAt <= now - EMBEDDING_IDENTITY_REFRESH_MS,
        );
        return refreshActiveEmbeddingIdentities(db, projectIdentity, due, now);
    }

    db.exec("BEGIN IMMEDIATE");
    const transactionStartedAt = performance.now();
    try {
        if (features.memoryEnabled) {
            recordScopeActiveIdentity(db, projectIdentity, "memory", currentProviderIdentity, now);
        }

        if (features.gitCommitEnabled) {
            recordScopeActiveIdentity(db, projectIdentity, "commit", currentProviderIdentity, now);
        }

        for (const { scope, rows } of legacy) {
            for (const { model_id } of rows) {
                // Preserve an embedding identity's activity time if another registration
                // refreshed it after the read-only model discovery.
                db.prepare(`INSERT OR IGNORE INTO embedding_identity_active
                    (project_path, scope, model_id, last_active_at) VALUES (?, ?, ?, ?)`).run(
                    projectIdentity,
                    scope,
                    model_id,
                    now,
                );
            }
        }

        // History embeddings depend only on the provider, which the early
        // return above already checked, so the chunk scope is always recorded.
        repairMisScopedCompartmentChunkEmbeddingsForProject(db, projectIdentity, repairIds);
        recordScopeActiveIdentity(db, projectIdentity, "chunk", currentChunkIdentity, now);
        db.exec("COMMIT");
        logSlowWriteTransaction("embedding_identity_record", transactionStartedAt);
        for (const { scope, model, rows } of legacy) {
            if (rows.length < 25) discovered.add(discoveryKey(scope, model));
        }
        return true;
    } catch (error) {
        try {
            db.exec("ROLLBACK");
        } catch {
            // The transaction may already be closed by SQLite after a fatal error.
        }
        throw error;
    }
}

function getStaleIdentityStatement(db: Database, scope: EmbeddingIdentityScope): PreparedStatement {
    const map = statementMapFor(staleIdentityStatements, scope);
    let stmt = map.get(db);
    if (!stmt) {
        stmt = db.prepare(
            `SELECT model_id AS modelId
             FROM embedding_identity_active
             WHERE project_path = ?
               AND scope = ?
               AND model_id <> ?
               AND last_active_at < ?`,
        );
        map.set(db, stmt);
    }
    return stmt;
}

function getDeleteActiveIdentityStatement(db: Database): PreparedStatement {
    let stmt = deleteActiveIdentityStatements.get(db);
    if (!stmt) {
        stmt = db.prepare(
            `DELETE FROM embedding_identity_active
             WHERE project_path = ? AND scope = ? AND model_id = ?`,
        );
        deleteActiveIdentityStatements.set(db, stmt);
    }
    return stmt;
}

function staleModelsForScope(
    db: Database,
    projectIdentity: string,
    scope: EmbeddingIdentityScope,
    currentModelId: string,
    cutoff: number,
    protectedModelIds: ReadonlySet<string> = new Set([currentModelId]),
): string[] {
    const rows = getStaleIdentityStatement(db, scope).all(
        projectIdentity,
        scope,
        currentModelId,
        cutoff,
    ) as StaleIdentityRow[];
    return rows
        .map((row) => row.modelId)
        .filter((modelId) => typeof modelId === "string" && !protectedModelIds.has(modelId));
}

export interface StaleEmbeddingSweepResult {
    memoryRowsDeleted: number;
    commitRowsDeleted: number;
    chunkRowsDeleted: number;
    trackingRowsDeleted: number;
}

function deleteStaleEmbeddingBatch(
    db: Database,
    scope: EmbeddingIdentityScope,
    projectIdentity: string,
    modelId: string,
    limit: number,
): number {
    if (scope === "memory") {
        return db
            .prepare(
                `DELETE FROM memory_embeddings
                 WHERE rowid IN (
                     SELECT me.rowid
                     FROM memory_embeddings me
                     WHERE me.memory_id IN (SELECT id FROM memories WHERE project_path = ?)
                        AND me.model_id = ?
                     LIMIT ?
                 )`,
            )
            .run(projectIdentity, modelId, limit).changes;
    }
    if (scope === "commit") {
        return db
            .prepare(
                `DELETE FROM git_commit_embeddings
                 WHERE rowid IN (
                     SELECT gce.rowid
                     FROM git_commit_embeddings gce
                     WHERE gce.sha IN (SELECT sha FROM git_commits WHERE project_path = ?)
                        AND gce.model_id = ?
                     LIMIT ?
                 )`,
            )
            .run(projectIdentity, modelId, limit).changes;
    }
    return db
        .prepare(
            `DELETE FROM compartment_chunk_embeddings
             WHERE id IN (
                 SELECT id
                 FROM compartment_chunk_embeddings
                 WHERE project_path = ? AND model_id = ?
                 LIMIT ?
             )`,
        )
        .run(projectIdentity, modelId, limit).changes;
}

function hasStaleEmbeddingRows(
    db: Database,
    scope: EmbeddingIdentityScope,
    projectIdentity: string,
    modelId: string,
): boolean {
    if (scope === "memory") {
        return Boolean(
            db
                .prepare(
                    `SELECT 1
                     FROM memory_embeddings me
                     WHERE me.memory_id IN (SELECT id FROM memories WHERE project_path = ?)
                        AND me.model_id = ?
                     LIMIT 1`,
                )
                .get(projectIdentity, modelId),
        );
    }
    if (scope === "commit") {
        return Boolean(
            db
                .prepare(
                    `SELECT 1
                     FROM git_commit_embeddings gce
                     WHERE gce.sha IN (SELECT sha FROM git_commits WHERE project_path = ?)
                        AND gce.model_id = ?
                     LIMIT 1`,
                )
                .get(projectIdentity, modelId),
        );
    }
    return Boolean(
        db
            .prepare(
                `SELECT 1
                 FROM compartment_chunk_embeddings
                 WHERE project_path = ? AND model_id = ?
                 LIMIT 1`,
            )
            .get(projectIdentity, modelId),
    );
}

export function sweepStaleEmbeddingIdentitiesForProject(
    db: Database,
    projectIdentity: string,
    now = Date.now(),
): StaleEmbeddingSweepResult {
    const snapshot = getProjectEmbeddingSnapshot(projectIdentity);
    const result: StaleEmbeddingSweepResult = {
        memoryRowsDeleted: 0,
        commitRowsDeleted: 0,
        chunkRowsDeleted: 0,
        trackingRowsDeleted: 0,
    };
    if (!snapshot) return result;

    // A degraded/untrusted config load must never drive deletion: the snapshot
    // we'd GC against may be last-known-good while the on-disk config is broken
    // or mid-migration. Reads keep serving the cached vectors; GC waits until a
    // trusted register clears the latch.
    if (untrustedLoadProjects.has(projectIdentity)) return result;

    const cutoff = now - EMBEDDING_IDENTITY_GC_GRACE_MS;
    const deleteTracking = getDeleteActiveIdentityStatement(db);
    const shadow = shadowRegistrations.get(projectIdentity);
    const protectedModels = {
        memory: new Set([snapshot.modelId, ...(shadow ? [shadow.modelId] : [])]),
        commit: new Set([snapshot.modelId, ...(shadow ? [shadow.modelId] : [])]),
        chunk: new Set([snapshot.chunkModelId, ...(shadow ? [shadow.chunkModelId] : [])]),
    };
    const scopes: Array<{
        scope: EmbeddingIdentityScope;
        enabled: boolean;
        currentModelId: string;
    }> = [
        {
            scope: "memory",
            enabled: snapshot.enabled && snapshot.modelId !== "off",
            currentModelId: snapshot.modelId,
        },
        {
            scope: "commit",
            enabled: snapshot.gitCommitEnabled && snapshot.modelId !== "off",
            currentModelId: snapshot.modelId,
        },
        {
            scope: "chunk",
            enabled: snapshot.historyEnabled && snapshot.chunkModelId !== "off",
            currentModelId: snapshot.chunkModelId,
        },
    ];

    // One invocation removes at most one bounded batch. Keeping the stale
    // identity marker until its final vector is gone makes later timer ticks
    // resume safely without holding a writer lock across the whole backlog.
    let remainingBudget = STALE_EMBEDDING_GC_BATCH_SIZE;
    // Model discovery runs before admission. Limit empty identities too: a vector
    // budget alone does not bound a sweep through thousands of expired markers.
    const candidates = scopes
        .flatMap(({ scope, enabled, currentModelId }) =>
            enabled
                ? staleModelsForScope(
                      db,
                      projectIdentity,
                      scope,
                      currentModelId,
                      cutoff,
                      protectedModels[scope],
                  )
                      .slice(0, STALE_EMBEDDING_GC_BATCH_SIZE)
                      .map((modelId) => ({ scope, modelId }))
                : [],
        )
        .slice(0, STALE_EMBEDDING_GC_BATCH_SIZE);
    if (candidates.length === 0) return result;
    db.exec("BEGIN IMMEDIATE");
    const transactionStartedAt = performance.now();
    try {
        for (const { scope, modelId } of candidates) {
            if (remainingBudget === 0) break;
            // A concurrent registration can refresh the marker between discovery
            // and admission. Never collect vectors for that refreshed identity.
            const marker = db
                .prepare(`SELECT last_active_at FROM embedding_identity_active
                    WHERE project_path = ? AND scope = ? AND model_id = ?`)
                .get(projectIdentity, scope, modelId) as { last_active_at: number } | undefined;
            if (!marker || marker.last_active_at >= cutoff) continue;
            const deleted = deleteStaleEmbeddingBatch(
                db,
                scope,
                projectIdentity,
                modelId,
                remainingBudget,
            );
            remainingBudget -= deleted;
            if (scope === "memory") result.memoryRowsDeleted += deleted;
            else if (scope === "commit") result.commitRowsDeleted += deleted;
            else result.chunkRowsDeleted += deleted;

            if (!hasStaleEmbeddingRows(db, scope, projectIdentity, modelId)) {
                result.trackingRowsDeleted += deleteTracking.run(
                    projectIdentity,
                    scope,
                    modelId,
                ).changes;
            } else if (deleted === 0) {
                // Avoid spinning through an unexpectedly undeletable backlog.
                remainingBudget = 0;
            }
        }
        db.exec("COMMIT");
        logSlowWriteTransaction("embedding_stale_gc", transactionStartedAt);
    } catch (error) {
        try {
            db.exec("ROLLBACK");
        } catch {
            // The transaction may already be closed by SQLite after a fatal error.
        }
        throw error;
    }

    if (result.memoryRowsDeleted > 0) invalidateProject(projectIdentity);
    return result;
}

export async function drainProjectEmbeddingIdentityMaintenance(
    db: Database,
    projectIdentity: string,
    budgetMs = 2000,
): Promise<number> {
    const snapshot = getProjectEmbeddingSnapshot(projectIdentity);
    if (!snapshot || untrustedLoadProjects.has(projectIdentity)) return 0;
    return drainBackgroundBatches(
        () =>
            recordActiveEmbeddingIdentity(
                db,
                projectIdentity,
                snapshot.modelId,
                snapshot.chunkModelId,
                { memoryEnabled: snapshot.enabled, gitCommitEnabled: snapshot.gitCommitEnabled },
            ),
        { budgetMs },
    );
}

export async function drainStaleEmbeddingIdentitiesForProject(
    db: Database,
    projectIdentity: string,
    budgetMs = 2000,
): Promise<StaleEmbeddingSweepResult> {
    const total: StaleEmbeddingSweepResult = {
        memoryRowsDeleted: 0,
        commitRowsDeleted: 0,
        chunkRowsDeleted: 0,
        trackingRowsDeleted: 0,
    };
    await drainBackgroundBatches(
        () => {
            const result = sweepStaleEmbeddingIdentitiesForProject(db, projectIdentity);
            total.memoryRowsDeleted += result.memoryRowsDeleted;
            total.commitRowsDeleted += result.commitRowsDeleted;
            total.chunkRowsDeleted += result.chunkRowsDeleted;
            total.trackingRowsDeleted += result.trackingRowsDeleted;
            return (
                result.memoryRowsDeleted +
                    result.commitRowsDeleted +
                    result.chunkRowsDeleted +
                    result.trackingRowsDeleted >
                0
            );
        },
        { budgetMs },
    );
    return total;
}

export function registerProjectEmbedding(
    db: Database,
    projectIdentity: string,
    config: EmbeddingConfig,
    features: EmbeddingFeatures,
    sourceDirectory: string,
): ProjectEmbeddingRegistrationSnapshot {
    const resolvedConfig = resolveEmbeddingConfig(config);
    if (resolvedConfig.provider === "local") {
        const pooling = getCachedLocalEmbeddingPooling(
            resolvedConfig.model?.trim() || DEFAULT_LOCAL_EMBEDDING_MODEL,
        );
        if (pooling?.status === "unresolved" || !pooling) {
            logLocalEmbeddingPoolingUnavailableOnce(
                resolvedConfig.model?.trim() || DEFAULT_LOCAL_EMBEDDING_MODEL,
                pooling?.reason ??
                    "pooling metadata has not been resolved by the background embedding bootstrap",
                log,
            );
        } else {
            logLocalEmbeddingPoolingDecisionOnce(
                resolvedConfig.model?.trim() || DEFAULT_LOCAL_EMBEDDING_MODEL,
                pooling,
                log,
            );
        }
        // Only a resolved, unsupported declaration stays inactive; unresolved metadata uses legacy mean vectors.
        if (pooling?.status === "unsupported") {
            return registerProjectInObservationMode(
                db,
                projectIdentity,
                sourceDirectory,
                resolvedConfig,
                pooling
                    ? `local model pooling is unsupported: ${pooling.reason}`
                    : "local model pooling metadata has not been resolved",
            );
        }
    }
    const providerIdentity = getEmbeddingProviderIdentity(resolvedConfig);
    const runtimeFingerprint = getRuntimeFingerprint(resolvedConfig);
    const chunkModelId = getChunkEmbeddingModelId(resolvedConfig, providerIdentity);
    const prior = projectRegistrations.get(projectIdentity);
    const canReuseProvider =
        prior !== undefined &&
        !prior.observationMode &&
        prior.runtimeFingerprint === runtimeFingerprint &&
        prior.providerIdentity === providerIdentity;
    recordActiveEmbeddingIdentity(db, projectIdentity, providerIdentity, chunkModelId, features);
    // Synthetic ledger sessions (this project's primary and shadow batch keys)
    // are never deleted through session teardown, so prune their expired rows
    // on every (re)registration to keep the ledger bounded.
    pruneSynapseBatchLedgerForProject(db, projectIdentity);
    // A trusted registration just landed — clear any prior untrusted-load latch
    // so GC can resume for this project.
    untrustedLoadProjects.delete(projectIdentity);
    const generationChanged =
        prior === undefined ||
        prior.observationMode ||
        prior.runtimeFingerprint !== runtimeFingerprint ||
        prior.chunkModelId !== chunkModelId ||
        !sameFeatures(prior.features, features);
    const generation = generationChanged ? ++globalRegistrationGeneration : prior.generation;
    const registration: ProjectEmbeddingRegistration = {
        projectIdentity,
        sourceDirectory,
        config: resolvedConfig,
        providerIdentity,
        runtimeFingerprint,
        provider: canReuseProvider ? prior.provider : null,
        generation,
        searchBackfillAfterId: generationChanged ? undefined : prior.searchBackfillAfterId,
        features: { ...features },
        modelId: providerIdentity === OFF_PROVIDER_IDENTITY ? "off" : providerIdentity,
        chunkModelId: providerIdentity === OFF_PROVIDER_IDENTITY ? "off" : chunkModelId,
        observationMode: false,
    };

    projectRegistrations.set(projectIdentity, registration);
    if (
        generationChanged ||
        !db
            .prepare(
                "SELECT 1 FROM embedding_registrations WHERE project_path = ? AND provider_identity = ? AND chunk_model_id = ? AND generation = ?",
            )
            .get(projectIdentity, providerIdentity, registration.chunkModelId, generation)
    ) {
        persistPrimaryDescriptor(db, registration);
    }

    if (!canReuseProvider) {
        disposeProvider(prior?.provider ?? null);
    }

    return snapshotFor(registration);
}

export function registerProjectShadowEmbedding(
    db: Database,
    projectIdentity: string,
    config: EmbeddingConfig,
    sourceDirectory: string,
    options: { manualBackfill?: boolean } = {},
): ProjectEmbeddingRegistrationSnapshot | null {
    const resolvedConfig = resolveEmbeddingConfig(config);
    if (resolvedConfig.provider !== "synapse") {
        throw new Error("Shadow embedding registration requires the synapse provider");
    }
    const providerIdentity = getEmbeddingProviderIdentity(resolvedConfig);
    const chunkModelId = getChunkEmbeddingModelId(resolvedConfig, providerIdentity);
    const provider = createProvider(resolvedConfig, {
        projectRoot: sourceDirectory,
        session: `shadow:${projectIdentity}`,
    });
    if (!provider) return null;
    const prior = shadowRegistrations.get(projectIdentity);
    // The epoch changes the request constraint, not the identity of stored vectors.
    if (
        prior &&
        prior.providerIdentity === providerIdentity &&
        synapseConfigFields(prior.config).tableEpoch ===
            synapseConfigFields(resolvedConfig).tableEpoch
    ) {
        void disposeProvider(provider);
        dbForShadowQueue.set(projectIdentity, db);
        persistShadowDescriptor(db, prior);
        const backfillAlreadyArmed =
            hasPendingShadowBackfill(projectIdentity) ||
            shadowQueue.some((item) => item.projectIdentity === projectIdentity);
        if (!backfillAlreadyArmed || options.manualBackfill === true) {
            maybeArmShadowBackfill(db, projectIdentity, prior, options.manualBackfill === true);
        }
        return {
            ...snapshotFor({
                projectIdentity,
                sourceDirectory,
                config: prior.config,
                providerIdentity: prior.providerIdentity,
                runtimeFingerprint: `shadow:${prior.providerIdentity}`,
                provider: prior.provider,
                generation: prior.generation,
                features: { memoryEnabled: true, gitCommitEnabled: true },
                modelId: prior.modelId,
                chunkModelId: prior.chunkModelId,
                observationMode: false,
            }),
            provider: "synapse",
        };
    }
    const generation = ++globalRegistrationGeneration;
    const registration: ShadowEmbeddingRegistration = {
        projectIdentity,
        sourceDirectory,
        config: resolvedConfig,
        provider,
        providerIdentity,
        modelId: providerIdentity,
        chunkModelId,
        generation,
    };
    shadowRegistrations.set(projectIdentity, registration);
    dbForShadowQueue.set(projectIdentity, db);
    if (prior) {
        clearShadowOverflowRetries(projectIdentity);
        disposeProvider(prior.provider);
        for (const scope of ["memory", "commit", "chunk"] as const) {
            const scopeKey = `${projectIdentity}:${scope}`;
            shadowBackfillLastIds.delete(scopeKey);
            shadowBackfillStopReasons.delete(scopeKey);
            shadowBackfillLastWriteOutcomes.delete(scopeKey);
        }
    }
    db.transaction(() => {
        const now = Date.now();
        recordScopeActiveIdentity(db, projectIdentity, "memory", registration.modelId, now);
        recordScopeActiveIdentity(db, projectIdentity, "commit", registration.modelId, now);
        recordScopeActiveIdentity(db, projectIdentity, "chunk", registration.chunkModelId, now);
        persistShadowDescriptor(db, registration);
    }).immediate();
    // Fill gaps in shadow coverage for the current identity. An epoch change
    // does not make vectors under that identity missing.
    maybeArmShadowBackfill(db, projectIdentity, registration, options.manualBackfill === true);
    return {
        projectIdentity,
        sourceDirectory,
        providerIdentity,
        runtimeFingerprint: `shadow:${providerIdentity}`,
        generation,
        features: { memoryEnabled: true, gitCommitEnabled: true },
        enabled: true,
        historyEnabled: true,
        gitCommitEnabled: true,
        modelId: registration.modelId,
        chunkModelId: registration.chunkModelId,
        model:
            "model" in resolvedConfig && typeof resolvedConfig.model === "string"
                ? resolvedConfig.model
                : registration.modelId,
        provider: "synapse",
        ...(synapseDescriptorFromConfig(resolvedConfig)
            ? { synapseDescriptor: synapseDescriptorFromConfig(resolvedConfig) }
            : {}),
    };
}

function startShadowWorker(): void {
    if (shadowWorker) return;
    shadowWorker = Promise.resolve()
        .then(runShadowWorker)
        .finally(() => {
            shadowWorker = null;
            if (shadowQueue.length > 0 || hasPendingShadowBackfill() || nextDeferredShadowScope()) {
                startShadowWorker();
            }
        });
}

export interface ShadowEmbeddingMeasurementCohort {
    modelId: string;
    chunkModelId: string;
    fingerprint: string;
    epoch: number;
    dims: number;
}

export function getShadowEmbeddingMeasurementCohort(
    projectIdentity: string,
): ShadowEmbeddingMeasurementCohort | null {
    const registration = shadowRegistrations.get(projectIdentity);
    if (!registration) return null;
    const fields = synapseConfigFields(registration.config);
    return {
        modelId: registration.modelId,
        chunkModelId: registration.chunkModelId,
        fingerprint: fields.fingerprint ?? "",
        epoch: fields.tableEpoch ?? 0,
        dims: fields.dims ?? 0,
    };
}

export function getPrimaryEmbeddingMeasurementCohort(
    projectIdentity: string,
): ShadowEmbeddingMeasurementCohort | null {
    const registration = projectRegistrations.get(projectIdentity);
    if (!registration) return null;
    const fields = synapseConfigFields(registration.config);
    return {
        modelId: registration.modelId,
        chunkModelId: registration.chunkModelId,
        fingerprint: fields.fingerprint ?? "",
        epoch: fields.tableEpoch ?? 0,
        dims: fields.dims ?? 0,
    };
}

export async function embedShadowTextForProject(
    projectIdentity: string,
    text: string,
    signal?: AbortSignal,
): Promise<Float32Array | null> {
    const registration = shadowRegistrations.get(projectIdentity);
    if (!registration) return null;
    try {
        const vector = await registration.provider.embed(text, signal, "query");
        return vector && !isSynapseEmbeddingTruncated(vector) ? vector : null;
    } catch (error) {
        log("[magic-context] Synapse shadow query failed:", error);
        return null;
    }
}

export function enqueueShadowEmbeddingItems(
    projectIdentity: string,
    scope: ShadowScope,
    ids: readonly string[],
): void {
    if (ids.length === 0 || !shadowRegistrations.has(projectIdentity)) return;
    if (shadowQueue.length >= SHADOW_MAX_QUEUED_ENTRIES || ids.length > SHADOW_MAX_ITEMS_PER_TICK) {
        deferShadowIds(getDeferredShadowScope(projectIdentity, scope), ids);
    } else {
        // A live entry can send a row that an in-flight historical batch also sends.
        // This behavior existed before the queue limit.
        shadowQueue.push({ projectIdentity, scope, ids: [...ids] });
    }
    startShadowWorker();
}

function getDeferredShadowScope(projectIdentity: string, scope: ShadowScope): DeferredShadowScope {
    const key = `${projectIdentity}:${scope}`;
    let deferred = deferredShadowScopes.get(key);
    if (!deferred) {
        deferred = { projectIdentity, scope, ids: new Set<string>(), scanNeeded: false };
        deferredShadowScopes.set(key, deferred);
    }
    return deferred;
}

function deferShadowIds(deferred: DeferredShadowScope, ids: readonly string[]): void {
    for (const id of ids) {
        if (deferred.ids.size < SHADOW_MAX_DEFERRED_IDS) deferred.ids.add(id);
        else if (!deferred.ids.has(id)) deferred.scanNeeded = true;
    }
}

function clearShadowOverflowRetries(projectIdentity: string, discard = false): void {
    for (const [key, deferred] of deferredShadowScopes) {
        if (deferred.projectIdentity !== projectIdentity) continue;
        if (deferred.timer !== undefined) clearTimeout(deferred.timer);
        deferred.timer = undefined;
        deferred.wakeAfterFlush = false;
        if (discard) deferredShadowScopes.delete(key);
    }
}

function nextDeferredShadowScope(): DeferredShadowScope | undefined {
    for (const deferred of deferredShadowScopes.values()) {
        if (
            deferred.timer === undefined &&
            !deferred.wakeAfterFlush &&
            (deferred.ids.size > 0 ||
                ((deferred.scanNeeded || deferred.scanParked) &&
                    !untrustedLoadProjects.has(deferred.projectIdentity)))
        ) {
            return deferred;
        }
    }
}

function delayDeferredShadowScope(deferred: DeferredShadowScope, retryAt?: number): void {
    const attemptedAt = shadowBackfillNow();
    const delay = Math.max(SHADOW_DEFERRED_RETRY_INTERVAL_MS, (retryAt ?? 0) - attemptedAt);
    const deadline = attemptedAt + delay;
    const wake = () => {
        const remaining = deadline - shadowBackfillNow();
        if (remaining > 0) {
            // A backward clock step must not start rapid timer wake-ups.
            const wait = Math.min(SHADOW_DEFERRED_RETRY_INTERVAL_MS, Math.max(1_000, remaining));
            deferred.timer = inRootAsyncContext(() => setTimeout(wake, wait));
            deferred.timer.unref?.();
            return;
        }
        deferred.timer = undefined;
        // A drain waits for eligible work, not a failed batch's retry loop.
        if (activeShadowFlushes > 0) {
            deferred.wakeAfterFlush = true;
            return;
        }
        startShadowWorker();
    };
    deferred.timer = inRootAsyncContext(() => setTimeout(wake, delay));
    deferred.timer.unref?.();
}

function armShadowOverflowScan(
    db: Database,
    shadow: ShadowEmbeddingRegistration,
    scope: ShadowScope,
): void {
    const projectIdentity = shadow.projectIdentity;
    const pending = pendingShadowBackfills.get(projectIdentity) ?? new Set<ShadowScope>();
    if (pending.has(scope)) return;
    resetShadowBackfillProgress(db, projectIdentity, scope, shadowModelIdForScope(shadow, scope));
    queueShadowBackfillScope(projectIdentity, scope);
}

function queueShadowBackfillScope(projectIdentity: string, scope: ShadowScope): void {
    const pending = pendingShadowBackfills.get(projectIdentity) ?? new Set<ShadowScope>();
    pending.add(scope);
    pendingShadowBackfills.set(projectIdentity, pending);
}

function shadowBackfillMissingBase(
    scope: Exclude<ShadowScope, "chunk">,
    primaryModelId: string,
    shadowModelId: string,
    projectIdentity: string,
): { sql: string; params: unknown[]; orderBy: string } {
    if (scope === "memory") {
        return {
            sql: `SELECT m.id AS id
                  FROM memories m
                  JOIN memory_embeddings mp ON mp.memory_id = m.id AND mp.model_id = ?
                  LEFT JOIN memory_embeddings ms ON ms.memory_id = m.id AND ms.model_id = ?
                  WHERE m.project_path = ? AND m.status = 'active' AND ms.memory_id IS NULL`,
            params: [primaryModelId, shadowModelId, projectIdentity],
            orderBy: " ORDER BY m.id",
        };
    }
    return {
        sql: `SELECT gc.sha AS id
              FROM git_commits gc
              JOIN git_commit_embeddings gp ON gp.sha = gc.sha AND gp.model_id = ?
              LEFT JOIN git_commit_embeddings gs ON gs.sha = gc.sha AND gs.model_id = ?
              WHERE gc.project_path = ? AND gs.sha IS NULL`,
        params: [primaryModelId, shadowModelId, projectIdentity],
        orderBy: " ORDER BY gc.committed_at DESC, gc.sha",
    };
}

/** One bounded chunk of shadow-backfill ids for a scope (empty when drained). */
function shadowBackfillMissingIds(
    db: Database,
    projectIdentity: string,
    scope: ShadowScope,
    primaryModelId: string,
    shadowModelId: string,
    limit: number,
    shadowMaxInputTokens: number,
): string[] {
    if (scope === "chunk") {
        return loadUnembeddedShadowChunkCandidates(
            db,
            projectIdentity,
            primaryModelId,
            shadowModelId,
            limit,
            shadowMaxInputTokens,
        ).map((candidate) => String(candidate.id));
    }
    const { sql, params, orderBy } = shadowBackfillMissingBase(
        scope,
        primaryModelId,
        shadowModelId,
        projectIdentity,
    );
    const rows = db.prepare(`${sql}${orderBy} LIMIT ?`).all(...params, limit) as Array<{
        id: number | string;
    }>;
    return rows.map((row) => String(row.id));
}

/** Total outstanding shadow-backfill rows for a scope (progress reporting). */
function countShadowBackfillMissing(
    db: Database,
    projectIdentity: string,
    scope: ShadowScope,
    primaryModelId: string,
    shadowModelId: string,
    shadowMaxInputTokens: number,
): number {
    if (scope === "chunk") {
        return loadUnembeddedShadowChunkCandidates(
            db,
            projectIdentity,
            primaryModelId,
            shadowModelId,
            Number.MAX_SAFE_INTEGER,
            shadowMaxInputTokens,
        ).length;
    }
    const { sql, params } = shadowBackfillMissingBase(
        scope,
        primaryModelId,
        shadowModelId,
        projectIdentity,
    );
    return (
        db.prepare(`SELECT COUNT(*) AS count FROM (${sql})`).get(...params) as { count: number }
    ).count;
}

function shadowModelIdForScope(
    registration: { modelId: string; chunkModelId: string },
    scope: ShadowScope,
): string {
    return scope === "chunk" ? registration.chunkModelId : registration.modelId;
}

function shadowMaxInputTokensFor(registration: ShadowEmbeddingRegistration): number {
    return normalizeCompartmentChunkMaxInputTokens(
        "max_input_tokens" in registration.config
            ? registration.config.max_input_tokens
            : undefined,
    );
}

function shadowBackfillCohortFingerprint(
    db: Database,
    projectIdentity: string,
    scope: ShadowScope,
    primaryModelId: string,
): unknown {
    if (scope === "memory") {
        return db
            .prepare(
                `SELECT COUNT(*) AS rowCount, MAX(m.id) AS maxId, MAX(m.updated_at) AS maxUpdatedAt
                 FROM memories m
                 JOIN memory_embeddings me ON me.memory_id = m.id AND me.model_id = ?
                 WHERE m.project_path = ? AND m.status = 'active'`,
            )
            .get(primaryModelId, projectIdentity);
    }
    if (scope === "commit") {
        return db
            .prepare(
                `SELECT COUNT(*) AS rowCount, MAX(gc.sha) AS maxId, MAX(gc.committed_at) AS maxUpdatedAt
                 FROM git_commits gc
                 JOIN git_commit_embeddings gce ON gce.sha = gc.sha AND gce.model_id = ?
                 WHERE gc.project_path = ?`,
            )
            .get(primaryModelId, projectIdentity);
    }
    return db
        .prepare(
            `SELECT COUNT(*) AS rowCount,
                    COUNT(DISTINCT compartment_id) AS compartmentCount,
                    MAX(compartment_id) AS maxId,
                    MAX(created_at) AS maxUpdatedAt
             FROM compartment_chunk_embeddings
             WHERE project_path = ? AND model_id = ?`,
        )
        .get(projectIdentity, primaryModelId);
}

function shadowBackfillCandidateBatch(
    db: Database,
    projectIdentity: string,
    scope: ShadowScope,
    primaryModelId: string,
    shadow: ShadowEmbeddingRegistration,
    limit: number,
    excludedIds?: ReadonlySet<string>,
): { ids: string[]; signature: string; missingIds: string[] } {
    const shadowModelId = shadowModelIdForScope(shadow, scope);
    const candidates = shadowBackfillMissingIds(
        db,
        projectIdentity,
        scope,
        primaryModelId,
        shadowModelId,
        limit + (excludedIds?.size ?? 0),
        shadowMaxInputTokensFor(shadow),
    );
    const ids = excludedIds
        ? candidates.filter((id) => !excludedIds.has(id)).slice(0, limit)
        : candidates;
    return {
        ids,
        missingIds: candidates,
        signature: sha256Prefix(
            stableStringify({
                scope,
                primaryModelId,
                shadowModelId,
                ids,
                cohort: shadowBackfillCohortFingerprint(db, projectIdentity, scope, primaryModelId),
            }),
            32,
        ),
    };
}

function hasPendingShadowBackfill(projectIdentity?: string): boolean {
    if (projectIdentity === undefined) return pendingShadowBackfills.size > 0;
    const scopes = pendingShadowBackfills.get(projectIdentity);
    return scopes !== undefined && scopes.size > 0;
}

function pumpShadowBackfill(inFlight?: ShadowQueueItem): void {
    for (const [projectIdentity, scopes] of pendingShadowBackfills) {
        const db = dbForShadowQueue.get(projectIdentity);
        const shadow = shadowRegistrations.get(projectIdentity);
        const primary = projectRegistrations.get(projectIdentity);
        if (!db || !shadow || !primary) {
            pendingShadowBackfills.delete(projectIdentity);
            continue;
        }
        for (const scope of [...scopes]) {
            if (shadowQueue.length >= SHADOW_MAX_QUEUED_ENTRIES) return;
            const primaryModelId = shadowModelIdForScope(primary, scope);
            const shadowModelId = shadowModelIdForScope(shadow, scope);
            const stallKey = `${projectIdentity}:${scope}`;
            let deferred = deferredShadowScopes.get(stallKey);
            if (deferred?.scanActive && untrustedLoadProjects.has(projectIdentity)) {
                deferred.scanParked = true;
                scopes.delete(scope);
                continue;
            }
            if (primaryModelId === "off" || shadowModelId === "off") {
                scopes.delete(scope);
                shadowBackfillLastIds.delete(stallKey);
                shadowBackfillLastWriteOutcomes.delete(stallKey);
                continue;
            }
            const excludedIds = new Set(deferred?.ids);
            let waitingForLive = false;
            const exclude = (item: ShadowQueueItem) => {
                if (item.projectIdentity !== projectIdentity || item.scope !== scope) return;
                for (const id of item.ids) excludedIds.add(id);
                if (item.historical) return;
                item.excludedBy = deferred ??= getDeferredShadowScope(projectIdentity, scope);
                waitingForLive = true;
            };
            for (const item of shadowQueue) exclude(item);
            if (inFlight) exclude(inFlight);
            // Keep a row with its current lane, including deferred IDs in a retry wait.
            const batch = shadowBackfillCandidateBatch(
                db,
                projectIdentity,
                scope,
                primaryModelId,
                shadow,
                SHADOW_MAX_ITEMS_PER_TICK,
                excludedIds,
            );
            if (batch.ids.length === 0) {
                if (waitingForLive) continue;
                const owner = deferred;
                if (owner && batch.missingIds.some((id) => owner.ids.has(id))) {
                    // Deferred IDs have a retry owner. Wait for that owner instead of
                    // recording a drain or polling the same empty selection.
                    owner.scanParked = true;
                    scopes.delete(scope);
                    continue;
                }
                shadowBackfillStopReasons.set(stallKey, "drained");
                scopes.delete(scope);
                shadowBackfillLastIds.delete(stallKey);
                shadowBackfillLastWriteOutcomes.delete(stallKey);
                updatePersistedShadowBackfillState(
                    db,
                    projectIdentity,
                    scope,
                    shadowModelId,
                    (state) => ({
                        ...state,
                        stopReason: "drained",
                        candidateSignature: undefined,
                        writeRefusalReason: undefined,
                        stoppedAt: shadowBackfillNow(),
                    }),
                );
                if (deferred) {
                    deferred.scanActive = false;
                    deferred.spillStallLogged = false;
                    if (deferred.ids.size === 0 && !deferred.scanNeeded && !deferred.timer) {
                        deferredShadowScopes.delete(stallKey);
                    }
                }
                continue;
            }
            const lastOutcome = shadowBackfillLastWriteOutcomes.get(stallKey);
            const sameBatch = shadowBackfillLastIds.get(stallKey) === batch.signature;
            if (
                sameBatch ||
                // An overflow scan must yield to deferred work even if producers
                // change the candidate batch while the provider is unavailable.
                (deferred?.scanActive &&
                    (lastOutcome?.refusalReason === "provider_returned_no_vectors" ||
                        lastOutcome?.refusalReason === "duplicate_submission_budget"))
            ) {
                if (waitingForLive) continue;
                const writeRefusalReason =
                    lastOutcome?.refusalReason ??
                    (lastOutcome && lastOutcome.writes > 0
                        ? "chunk_window_contract_mismatch"
                        : "unknown_write_rejection");
                shadowBackfillStopReasons.set(stallKey, "stalled_no_progress");
                updatePersistedShadowBackfillState(
                    db,
                    projectIdentity,
                    scope,
                    shadowModelId,
                    (state) => ({
                        ...state,
                        stopReason: "stalled_no_progress",
                        candidateSignature: sameBatch ? batch.signature : undefined,
                        writeRefusalReason,
                        stoppedAt: shadowBackfillNow(),
                    }),
                );
                if (deferred?.scanActive) {
                    if (!deferred.spillStallLogged) {
                        deferred.spillStallLogged = true;
                        log(
                            `[shadow] backfill scope ${scope} for ${projectIdentity} retired without progress — ` +
                                `${describeShadowBackfillWriteRefusal(writeRefusalReason)}; ` +
                                `${batch.ids.length}+ items remain; the overflow scan will retry when the scope retry timer permits`,
                        );
                    }
                } else {
                    log(
                        `[shadow] backfill scope ${scope} for ${projectIdentity} retired without progress — ` +
                            `${describeShadowBackfillWriteRefusal(writeRefusalReason)}; ` +
                            `${batch.ids.length}+ items remain and automatic registration will not retry unchanged candidates`,
                    );
                }
                scopes.delete(scope);
                shadowBackfillLastIds.delete(stallKey);
                shadowBackfillLastWriteOutcomes.delete(stallKey);
                if (deferred?.scanActive) {
                    deferred.scanActive = false;
                    deferred.scanNeeded = true;
                    if (deferred.timer === undefined) {
                        delayDeferredShadowScope(deferred, lastOutcome?.retryAt);
                    }
                }
                continue;
            }
            shadowBackfillLastIds.set(stallKey, batch.signature);
            shadowQueue.push({ projectIdentity, scope, ids: batch.ids, historical: true });
        }
        if (scopes.size === 0) pendingShadowBackfills.delete(projectIdentity);
    }
}

function resetShadowBackfillProgress(
    db: Database,
    projectIdentity: string,
    scope: ShadowScope,
    modelId: string,
): void {
    const stallKey = `${projectIdentity}:${scope}`;
    shadowBackfillStopReasons.delete(stallKey);
    shadowBackfillLastIds.delete(stallKey);
    shadowBackfillLastWriteOutcomes.delete(stallKey);
    updatePersistedShadowBackfillState(db, projectIdentity, scope, modelId, (state) => ({
        ...state,
        stopReason: undefined,
        candidateSignature: undefined,
        writeRefusalReason: undefined,
        stoppedAt: undefined,
    }));
}

function maybeArmShadowBackfill(
    db: Database,
    projectIdentity: string,
    shadow: ShadowEmbeddingRegistration,
    manualBackfill = false,
): void {
    if (untrustedLoadProjects.has(projectIdentity)) return;
    const primary = projectRegistrations.get(projectIdentity);
    if (!primary) return;
    if (manualBackfill) clearShadowOverflowRetries(projectIdentity);
    const pending = new Set<ShadowScope>();
    for (const scope of ["memory", "commit", "chunk"] as const) {
        const deferred = deferredShadowScopes.get(`${projectIdentity}:${scope}`);
        if (deferred?.timer !== undefined || deferred?.wakeAfterFlush) continue;
        const primaryModelId = shadowModelIdForScope(primary, scope);
        const shadowModelId = shadowModelIdForScope(shadow, scope);
        const stallKey = `${projectIdentity}:${scope}`;
        if (primaryModelId === "off" || shadowModelId === "off") continue;
        // Memory rows are embedded only while the memory feature is on; the
        // shadow model must not embed them either.
        if (scope === "memory" && !primary.features.memoryEnabled) continue;
        const batch = shadowBackfillCandidateBatch(
            db,
            projectIdentity,
            scope,
            primaryModelId,
            shadow,
            SHADOW_MAX_ITEMS_PER_TICK,
        );
        const persisted = getPersistedShadowBackfillState(
            db,
            projectIdentity,
            scope,
            shadowModelId,
        );
        if (batch.ids.length === 0) {
            if (persisted?.stopReason === "stalled_no_progress") {
                shadowBackfillStopReasons.set(stallKey, "drained");
                updatePersistedShadowBackfillState(
                    db,
                    projectIdentity,
                    scope,
                    shadowModelId,
                    (state) => ({
                        ...state,
                        stopReason: "drained",
                        candidateSignature: undefined,
                        writeRefusalReason: undefined,
                        stoppedAt: shadowBackfillNow(),
                    }),
                );
            }
            continue;
        }
        if (
            !manualBackfill &&
            persisted?.stopReason === "stalled_no_progress" &&
            persisted.candidateSignature === batch.signature
        ) {
            shadowBackfillStopReasons.set(stallKey, "stalled_no_progress");
            continue;
        }
        resetShadowBackfillProgress(db, projectIdentity, scope, shadowModelId);
        pending.add(scope);
    }
    if (pending.size === 0) return;
    pendingShadowBackfills.set(projectIdentity, pending);
    // Run backfill after the queue drains to prevent a second request for the same rows.
    startShadowWorker();
}

/** Outstanding shadow-backfill rows per scope, for progress/status reporting. */
export function getShadowBackfillRemaining(
    db: Database,
    projectIdentity: string,
): { memory: number; commit: number; chunk: number } {
    const remaining = { memory: 0, commit: 0, chunk: 0 };
    const primary = projectRegistrations.get(projectIdentity);
    const shadow = shadowRegistrations.get(projectIdentity);
    if (!primary || !shadow) return remaining;
    for (const scope of ["memory", "commit", "chunk"] as const) {
        const primaryModelId = shadowModelIdForScope(primary, scope);
        const shadowModelId = shadowModelIdForScope(shadow, scope);
        if (primaryModelId === "off" || shadowModelId === "off") continue;
        remaining[scope] = countShadowBackfillMissing(
            db,
            projectIdentity,
            scope,
            primaryModelId,
            shadowModelId,
            shadowMaxInputTokensFor(shadow),
        );
    }
    return remaining;
}

/**
 * Drain the shadow queue and any pending historical backfills to completion.
 * Used by tests and the manual backfill script; the running plugin never calls
 * this (it relies on the self-restarting bounded worker). `onSettled` fires
 * after each bounded worker pass so callers can report progress.
 */
export async function flushShadowEmbeddingBacklog(
    projectIdentity?: string,
    onSettled?: () => void | Promise<void>,
): Promise<void> {
    activeShadowFlushes += 1;
    try {
        if (shadowQueue.length > 0 || hasPendingShadowBackfill(projectIdentity)) {
            startShadowWorker();
        }
        for (;;) {
            const worker = shadowWorker;
            if (worker) {
                await worker;
                await onSettled?.();
                continue;
            }
            if (shadowQueue.length === 0 && !hasPendingShadowBackfill(projectIdentity)) return;
            // A fresh registration may arm backfill without a queue push.
            startShadowWorker();
            if (!shadowWorker) await new Promise((resolve) => setTimeout(resolve, 10));
            await onSettled?.();
        }
    } finally {
        activeShadowFlushes -= 1;
        if (activeShadowFlushes === 0) {
            for (const deferred of deferredShadowScopes.values()) {
                if (!deferred.wakeAfterFlush) continue;
                deferred.wakeAfterFlush = false;
                startShadowWorker();
            }
        }
    }
}

async function embedShadowItems(
    registration: ShadowEmbeddingRegistration,
    items: readonly { id: string; text: string; contentSha256: string }[],
    db: Database,
    scope: ShadowScope,
): Promise<{
    vectors: Map<string, Float32Array>;
    refusalReason?: ShadowBackfillWriteRefusalReason;
    retryAt: number;
}> {
    const raw = registration.config as unknown as Record<string, unknown>;
    const fingerprint = typeof raw.synapse_fingerprint === "string" ? raw.synapse_fingerprint : "";
    const tableEpoch = typeof raw.synapse_table_epoch === "number" ? raw.synapse_table_epoch : 0;
    const requestKey = getSynapseBatchRequestKey({
        model: typeof raw.model === "string" ? raw.model : SYNAPSE_DEFAULT_MODEL,
        fingerprint,
        tableEpoch,
        items,
    });
    const sessionId = `shadow:${registration.projectIdentity}`;
    const now = shadowBackfillNow();
    const prior = db
        .prepare(
            `SELECT updated_at AS updatedAt
             FROM synapse_batch_ledger
             WHERE session_id = ? AND request_key = ?`,
        )
        .get(sessionId, requestKey) as { updatedAt?: number } | undefined;
    if (
        typeof prior?.updatedAt === "number" &&
        now - prior.updatedAt >= 0 &&
        now - prior.updatedAt < SHADOW_RESUBMIT_WINDOW_MS
    ) {
        const modelId = shadowModelIdForScope(registration, scope);
        const state = getPersistedShadowBackfillState(
            db,
            registration.projectIdentity,
            scope,
            modelId,
        );
        if (
            state?.budgetLogRequestKey !== requestKey ||
            typeof state.budgetLoggedAt !== "number" ||
            now - state.budgetLoggedAt >= SHADOW_RESUBMIT_WINDOW_MS
        ) {
            log(
                `[shadow] skipped duplicate ${scope} batch for ${registration.projectIdentity}; ` +
                    "the same content was submitted within the one-hour provider budget",
            );
            updatePersistedShadowBackfillState(
                db,
                registration.projectIdentity,
                scope,
                modelId,
                (current) => ({
                    ...current,
                    budgetLogRequestKey: requestKey,
                    budgetLoggedAt: now,
                }),
            );
        }
        return {
            vectors: new Map(),
            refusalReason: "duplicate_submission_budget",
            retryAt: prior.updatedAt + SHADOW_RESUBMIT_WINDOW_MS,
        };
    }
    beginSynapseBatchLedger(
        db,
        {
            sessionId,
            projectPath: registration.projectIdentity,
            scope,
            manifest: items.map(({ id, contentSha256 }) => ({ id, contentSha256 })),
            requestKey,
        },
        now,
    );
    try {
        if (registration.provider.embedItems) {
            const returned = await registration.provider.embedItems(items);
            const vectors = new Map(
                [...returned].filter(([, vector]) => !isSynapseEmbeddingTruncated(vector)),
            );
            finishSynapseBatchLedger(
                db,
                sessionId,
                requestKey,
                vectors.size === items.length ? "complete" : "partial",
                shadowBackfillNow(),
            );
            return {
                vectors,
                retryAt: shadowBackfillNow() + SHADOW_RESUBMIT_WINDOW_MS,
                ...(vectors.size === 0
                    ? ({ refusalReason: "provider_returned_no_vectors" } as const)
                    : {}),
            };
        }
        const positional = await registration.provider.embedBatch(items.map((item) => item.text));
        const vectors = new Map(
            items.flatMap((item, index) => {
                const vector = positional[index];
                return vector && !isSynapseEmbeddingTruncated(vector)
                    ? [[item.id, vector] as const]
                    : [];
            }),
        );
        finishSynapseBatchLedger(
            db,
            sessionId,
            requestKey,
            vectors.size === items.length ? "complete" : "partial",
            shadowBackfillNow(),
        );
        return {
            vectors,
            retryAt: shadowBackfillNow() + SHADOW_RESUBMIT_WINDOW_MS,
            ...(vectors.size === 0
                ? ({ refusalReason: "provider_returned_no_vectors" } as const)
                : {}),
        };
    } catch (error) {
        finishSynapseBatchLedger(db, sessionId, requestKey, "failed", shadowBackfillNow());
        throw error;
    }
}

async function processShadowQueueItem(item: ShadowQueueItem): Promise<ShadowBackfillWriteOutcome> {
    const registration = shadowRegistrations.get(item.projectIdentity);
    if (!registration) return { writes: 0, refusalReason: "candidate_rows_changed" };
    const boundedIds = item.ids.slice(0, SHADOW_MAX_ITEMS_PER_TICK);
    if (item.scope === "memory") {
        const db = dbForShadowQueue.get(item.projectIdentity);
        if (!db) return { writes: 0, refusalReason: "candidate_rows_changed" };
        const placeholders = boundedIds.map(() => "?").join(",");
        const rows = db
            .prepare(
                `SELECT id, content, normalized_hash FROM memories
                 WHERE project_path = ? AND id IN (${placeholders}) AND status = 'active'`,
            )
            .all(item.projectIdentity, ...boundedIds.map((id) => Number(id))) as Array<{
            id: number;
            content: string;
            normalized_hash: string;
        }>;
        if (rows.length === 0) return { writes: 0, refusalReason: "candidate_rows_changed" };
        const embedded = await embedShadowItems(
            registration,
            rows.map((row) => ({
                id: `memory:${row.id}`,
                text: row.content,
                contentSha256: contentSha256(row.content),
            })),
            db,
            "memory",
        );
        // The provider call above can take seconds (or minutes on a cold model
        // load). unregisterProjectShadowEmbedding may have retired this shadow
        // while we were waiting, so re-check the live registration before
        // writing any vectors.
        const live = shadowRegistrations.get(item.projectIdentity);
        if (!live || live.generation !== registration.generation) {
            return { writes: 0, refusalReason: "registration_retired_during_embed" };
        }
        const writtenIds: string[] = [];
        let hashGuardRejected = false;
        db.transaction(() => {
            for (const row of rows) {
                const vector = embedded.vectors.get(`memory:${row.id}`);
                if (!vector) continue;
                if (
                    saveEmbeddingIfHashMatches(
                        db,
                        row.id,
                        vector,
                        registration.modelId,
                        row.normalized_hash,
                    )
                ) {
                    writtenIds.push(String(row.id));
                } else {
                    hashGuardRejected = true;
                }
            }
        }).immediate();
        return {
            writes: writtenIds.length,
            writtenIds,
            retryAt: embedded.retryAt,
            ...(writtenIds.length === 0
                ? {
                      refusalReason:
                          embedded.refusalReason ??
                          (hashGuardRejected
                              ? "memory_hash_guard_rejected"
                              : "provider_returned_no_vectors"),
                  }
                : {}),
        };
    }
    if (item.scope === "commit") {
        const db = dbForShadowQueue.get(item.projectIdentity);
        if (!db) return { writes: 0, refusalReason: "candidate_rows_changed" };
        const placeholders = boundedIds.map(() => "?").join(",");
        const rows = db
            .prepare(
                `SELECT sha, message FROM git_commits WHERE project_path = ? AND sha IN (${placeholders})`,
            )
            .all(item.projectIdentity, ...boundedIds) as Array<{ sha: string; message: string }>;
        if (rows.length === 0) return { writes: 0, refusalReason: "candidate_rows_changed" };
        const embedded = await embedShadowItems(
            registration,
            rows.map((row) => ({
                id: `commit:${row.sha}`,
                text: row.message,
                contentSha256: contentSha256(row.message),
            })),
            db,
            "commit",
        );
        // Re-check after the provider round-trip; see the memory scope above.
        const live = shadowRegistrations.get(item.projectIdentity);
        if (!live || live.generation !== registration.generation) {
            return { writes: 0, refusalReason: "registration_retired_during_embed" };
        }
        const writtenIds: string[] = [];
        db.transaction(() => {
            for (const row of rows) {
                const vector = embedded.vectors.get(`commit:${row.sha}`);
                if (!vector) continue;
                saveCommitEmbedding(db, row.sha, vector, registration.modelId);
                writtenIds.push(row.sha);
            }
        }).immediate();
        return {
            writes: writtenIds.length,
            writtenIds,
            retryAt: embedded.retryAt,
            ...(writtenIds.length === 0
                ? { refusalReason: embedded.refusalReason ?? "provider_returned_no_vectors" }
                : {}),
        };
    }

    const db = dbForShadowQueue.get(item.projectIdentity);
    if (!db) return { writes: 0, refusalReason: "candidate_rows_changed" };
    const placeholders = boundedIds.map(() => "?").join(",");
    const candidates = db
        .prepare(
            `SELECT id, session_id, start_message, end_message
             FROM compartments WHERE id IN (${placeholders})`,
        )
        .all(...boundedIds.map((id) => Number(id))) as Array<{
        id: number;
        session_id: string;
        start_message: number;
        end_message: number;
    }>;
    if (candidates.length === 0) {
        return { writes: 0, refusalReason: "candidate_rows_changed" };
    }
    const prepared: Array<{
        candidate: (typeof candidates)[number];
        windows: ReturnType<typeof chunkCanonicalText>;
        windowSourceKey: string;
    }> = [];
    let ftsMappingIncomplete = false;
    let emptyCanonicalText = false;
    for (const candidate of candidates) {
        const mappedText = buildCanonicalChunkTextFromFts(
            db,
            candidate.session_id,
            candidate.start_message,
            candidate.end_message,
        );
        if (mappedText === null) {
            ftsMappingIncomplete = true;
        } else {
            const text = mappedText || buildCompartmentSummaryFallbackText(db, candidate.id);
            const shadowMaxInputTokens = shadowMaxInputTokensFor(registration);
            const windows = chunkCanonicalText(
                text,
                candidate.start_message,
                candidate.end_message,
                shadowMaxInputTokens,
            );
            const windowSourceKey = chunkWindowSourceKey(
                text,
                candidate.start_message,
                candidate.end_message,
                shadowMaxInputTokens,
            );
            if (windows.length > 0) prepared.push({ candidate, windows, windowSourceKey });
            else emptyCanonicalText = true;
        }
        await new Promise<void>((resolve) => setTimeout(resolve, 0));
    }
    if (prepared.length === 0) {
        return {
            writes: 0,
            refusalReason: ftsMappingIncomplete
                ? "chunk_fts_mapping_incomplete"
                : "chunk_empty_canonical_text",
        };
    }
    const items = prepared.flatMap((item) =>
        item.windows.map((window) => ({
            id: `chunk:${item.candidate.id}:${window.windowIndex}`,
            text: window.text,
            contentSha256: contentSha256(window.text),
        })),
    );
    const embedded = await embedShadowItems(registration, items, db, "chunk");
    // Re-check after the provider round-trip; see the memory scope above.
    const live = shadowRegistrations.get(item.projectIdentity);
    if (!live || live.generation !== registration.generation) {
        return { writes: 0, refusalReason: "registration_retired_during_embed" };
    }
    const writtenIds: string[] = [];
    let partialVectorSet = false;
    for (const item of prepared) {
        const rows: SaveCompartmentChunkEmbeddingInput[] = item.windows.flatMap((window) => {
            const vector = embedded.vectors.get(`chunk:${item.candidate.id}:${window.windowIndex}`);
            return vector
                ? [
                      {
                          compartmentId: item.candidate.id,
                          sessionId: item.candidate.session_id,
                          projectPath: registration.projectIdentity,
                          window,
                          modelId: registration.chunkModelId,
                          vector,
                      },
                  ]
                : [];
        });
        if (rows.length === item.windows.length) {
            replaceCompartmentChunkEmbeddings(db, rows, item.windowSourceKey);
            writtenIds.push(String(item.candidate.id));
        } else {
            partialVectorSet = true;
        }
    }
    return {
        writes: writtenIds.length,
        writtenIds,
        retryAt: embedded.retryAt,
        ...(writtenIds.length === 0
            ? {
                  refusalReason:
                      embedded.refusalReason ??
                      (partialVectorSet
                          ? "chunk_partial_vector_set"
                          : ftsMappingIncomplete
                            ? "chunk_fts_mapping_incomplete"
                            : emptyCanonicalText
                              ? "chunk_empty_canonical_text"
                              : "unknown_write_rejection"),
              }
            : {}),
    };
}

const dbForShadowQueue = new Map<string, Database>();

async function processDeferredShadowScope(deferred: DeferredShadowScope): Promise<number> {
    const { projectIdentity, scope } = deferred;
    const key = `${projectIdentity}:${scope}`;
    const shadow = shadowRegistrations.get(projectIdentity);
    const primary = projectRegistrations.get(projectIdentity);
    const db = dbForShadowQueue.get(projectIdentity);
    if (
        !shadow ||
        !primary ||
        !db ||
        shadowModelIdForScope(primary, scope) === "off" ||
        (scope === "memory" && !primary.features.memoryEnabled)
    ) {
        deferredShadowScopes.delete(key);
        return 0;
    }
    const current = () =>
        deferredShadowScopes.get(key) === deferred &&
        shadowRegistrations.get(projectIdentity) === shadow;
    const ids: string[] = [];
    for (const id of deferred.ids) {
        ids.push(id);
        if (ids.length === SHADOW_MAX_ITEMS_PER_TICK) break;
    }
    let attemptedIds = false;
    try {
        if (!untrustedLoadProjects.has(projectIdentity)) {
            if (deferred.scanNeeded) {
                armShadowOverflowScan(db, shadow, scope);
                deferred.scanNeeded = false;
                deferred.scanActive = true;
                deferred.scanParked = false;
            } else if (deferred.scanParked) {
                queueShadowBackfillScope(projectIdentity, scope);
                deferred.scanParked = false;
            }
        }
        if (ids.length > 0) {
            attemptedIds = true;
            const outcome = await processShadowQueueItem({ projectIdentity, scope, ids });
            if (!current()) return ids.length;
            for (const id of outcome.writtenIds ?? []) deferred.ids.delete(id);
            if (outcome.refusalReason === "candidate_rows_changed") {
                for (const id of ids) deferred.ids.delete(id);
            } else if (ids.some((id) => deferred.ids.has(id))) {
                delayDeferredShadowScope(deferred, outcome.retryAt);
            }
        }
    } catch (error) {
        if (current()) delayDeferredShadowScope(deferred);
        logShadowWriteFailure(error);
    }
    if (current()) {
        if (attemptedIds) {
            // Move unwritten IDs behind IDs that did not get a turn in this batch.
            for (const id of ids) if (deferred.ids.delete(id)) deferred.ids.add(id);
        }
        deferredShadowScopes.delete(key);
        if (
            deferred.ids.size > 0 ||
            deferred.scanNeeded ||
            deferred.scanParked ||
            deferred.scanActive ||
            pendingShadowBackfills.get(projectIdentity)?.has(scope)
        ) {
            deferredShadowScopes.set(key, deferred);
        }
    }
    return ids.length;
}

function logShadowWriteFailure(error: unknown): void {
    log("[magic-context] Synapse shadow write failed:", error);
}

function pumpShadowBackfillSafely(inFlight?: ShadowQueueItem): void {
    try {
        pumpShadowBackfill(inFlight);
    } catch (error) {
        logShadowWriteFailure(error);
        for (const [projectIdentity, scopes] of pendingShadowBackfills) {
            for (const scope of scopes) {
                const retry = getDeferredShadowScope(projectIdentity, scope);
                retry.scanParked = true;
                if (retry.timer === undefined) delayDeferredShadowScope(retry);
            }
        }
        pendingShadowBackfills.clear();
    }
}

let preferDeferred = false;

async function runShadowWorker(): Promise<void> {
    const startedAt = Date.now();
    let processed = 0;
    let processedBytes = 0;
    for (;;) {
        if (
            processed >= SHADOW_MAX_ITEMS_PER_TICK ||
            Date.now() - startedAt >= SHADOW_MAX_WALL_CLOCK_MS
        ) {
            break;
        }
        const deferred = nextDeferredShadowScope();
        // A ready deferred batch gets a turn after at most one live batch, across passes too.
        if (deferred && (preferDeferred || shadowQueue.length === 0)) {
            preferDeferred = false;
            processed += await processDeferredShadowScope(deferred);
            await new Promise((resolve) => setTimeout(resolve, 0));
            continue;
        }
        if (shadowQueue.length === 0) {
            // Live mirror writes are drained; top up from any pending historical
            // backfill before idling so a rotation backlog drains incrementally.
            pumpShadowBackfillSafely();
            if (shadowQueue.length === 0) break;
        }
        const item = shadowQueue.shift();
        if (!item) break;
        const itemBytes = item.ids.reduce((total, id) => total + id.length, 0);
        if (processed > 0 && processedBytes + itemBytes > SHADOW_MAX_BYTES_PER_TICK) {
            shadowQueue.unshift(item);
            break;
        }
        // Once queued, a historical spill batch has at most one queue of items ahead of it.
        if (
            !item.historical &&
            !shadowQueue.some((queued) => queued.historical) &&
            [...deferredShadowScopes.values()].some((scope) => scope.scanActive)
        ) {
            pumpShadowBackfillSafely(item);
        }
        // A worker item may outlive its registration: retirement or a re-arm can
        // land while the provider call is in flight. Publishing the outcome then
        // re-creates state that retirement just cleared, and the stall detector
        // reads that map — so a retired item's refusal could be attributed to a
        // freshly re-armed registration and stop its backfill. Only record the
        // outcome when the registration this item started under is still live.
        const generationAtStart = shadowRegistrations.get(item.projectIdentity)?.generation;
        const isStillCurrent = (): boolean =>
            generationAtStart !== undefined &&
            shadowRegistrations.get(item.projectIdentity)?.generation === generationAtStart;
        let outcome: ShadowBackfillWriteOutcome | undefined;
        try {
            outcome = await processShadowQueueItem(item);
            if (item.historical && isStillCurrent()) {
                if (outcome.writes > 0) {
                    const deferred = deferredShadowScopes.get(
                        `${item.projectIdentity}:${item.scope}`,
                    );
                    if (deferred) deferred.spillStallLogged = false;
                }
                shadowBackfillLastWriteOutcomes.set(
                    `${item.projectIdentity}:${item.scope}`,
                    outcome,
                );
            }
        } catch (error) {
            if (item.historical && isStillCurrent()) {
                shadowBackfillLastWriteOutcomes.set(`${item.projectIdentity}:${item.scope}`, {
                    writes: 0,
                    refusalReason: "provider_returned_no_vectors",
                });
            }
            logShadowWriteFailure(error);
        }
        const owner = item.excludedBy;
        // Rotation keeps the deferred scope. Unregister removes it, so an old call
        // cannot restore retries after unregister, even if a new lane is active.
        if (
            owner &&
            deferredShadowScopes.get(`${item.projectIdentity}:${item.scope}`) === owner &&
            outcome?.refusalReason !== "candidate_rows_changed"
        ) {
            const currentOutcome = isStillCurrent() ? outcome : undefined;
            const written = new Set(currentOutcome?.writtenIds);
            const unwritten = item.ids.filter((id) => !written.has(id));
            if (unwritten.length > 0) {
                deferShadowIds(owner, unwritten);
                if (owner.timer === undefined)
                    delayDeferredShadowScope(owner, currentOutcome?.retryAt);
            }
        }
        preferDeferred = shadowRegistrations.size > 0;
        processed += item.ids.length;
        processedBytes += itemBytes;
        await new Promise((resolve) => setTimeout(resolve, 0));
    }
}

export function registerProjectInObservationMode(
    db: Database,
    projectIdentity: string,
    sourceDirectory: string,
    failedConfig: EmbeddingConfig,
    failureSummary: string,
    memoryDisabledReason?: string,
): ProjectEmbeddingRegistrationSnapshot {
    void db;
    const prior = projectRegistrations.get(projectIdentity);
    const runtimeFingerprint = `observation:${sha256Prefix(failureSummary)}`;
    const generation =
        prior?.runtimeFingerprint === runtimeFingerprint && prior.observationMode
            ? prior.generation
            : ++globalRegistrationGeneration;
    const registration: ProjectEmbeddingRegistration = {
        projectIdentity,
        sourceDirectory,
        config: resolveEmbeddingConfig(failedConfig),
        providerIdentity: OFF_PROVIDER_IDENTITY,
        runtimeFingerprint,
        provider: null,
        generation,
        features: { memoryEnabled: false, gitCommitEnabled: false },
        modelId: "off",
        chunkModelId: "off",
        observationMode: true,
        memoryDisabledReason,
    };

    projectRegistrations.set(projectIdentity, registration);
    disposeProvider(prior?.provider ?? null);

    return snapshotFor(registration);
}

export function unregisterProjectShadowEmbedding(projectIdentity: string): void {
    const shadow = shadowRegistrations.get(projectIdentity);
    clearShadowOverflowRetries(projectIdentity, true);
    shadowRegistrations.delete(projectIdentity);
    if (shadowRegistrations.size === 0) preferDeferred = false;
    dbForShadowQueue.delete(projectIdentity);
    pendingShadowBackfills.delete(projectIdentity);
    for (let index = shadowQueue.length - 1; index >= 0; index -= 1) {
        if (shadowQueue[index].projectIdentity === projectIdentity) shadowQueue.splice(index, 1);
    }
    for (const scope of ["memory", "commit", "chunk"] as const) {
        const key = `${projectIdentity}:${scope}`;
        shadowBackfillLastIds.delete(key);
        shadowBackfillStopReasons.delete(key);
        shadowBackfillLastWriteOutcomes.delete(key);
    }
    // Production always constructs a distinct shadow instance, but a test factory
    // (or a future cache) can hand out the same object as the primary. Disposing
    // that shared instance would take the primary lane down with the shadow.
    const primaryProvider = projectRegistrations.get(projectIdentity)?.provider ?? null;
    if (shadow?.provider && shadow.provider !== primaryProvider) {
        disposeProvider(shadow.provider);
    }
}

export function unregisterProjectEmbedding(projectIdentity: string): Promise<void> {
    const prior = projectRegistrations.get(projectIdentity);
    const shadow = shadowRegistrations.get(projectIdentity);
    if (!prior && !shadow) return Promise.resolve();
    clearShadowOverflowRetries(projectIdentity, true);
    projectRegistrations.delete(projectIdentity);
    shadowRegistrations.delete(projectIdentity);
    if (shadowRegistrations.size === 0) preferDeferred = false;
    dbForShadowQueue.delete(projectIdentity);
    globalRegistrationGeneration += 1;
    return Promise.all([
        disposeProvider(prior?.provider ?? null),
        disposeProvider(shadow?.provider ?? null),
    ]).then(() => {});
}

export function getProjectEmbeddingSnapshot(
    projectIdentity: string,
): ProjectEmbeddingRegistrationSnapshot | null {
    const registration = projectRegistrations.get(projectIdentity);
    return registration ? snapshotFor(registration) : null;
}

export function readSearchBackfillCursor(
    projectIdentity: string,
    generation: number,
): number | undefined {
    const registration = projectRegistrations.get(projectIdentity);
    return registration?.generation === generation ? registration.searchBackfillAfterId : undefined;
}

export function writeSearchBackfillCursor(
    projectIdentity: string,
    generation: number,
    expected: number | undefined,
    afterId: number | undefined,
): void {
    const registration = projectRegistrations.get(projectIdentity);
    if (registration?.generation === generation && registration.searchBackfillAfterId === expected)
        registration.searchBackfillAfterId = afterId;
}

/**
 * Install a worker-local search runtime backed by the owner's provider bridge.
 * This does not register a project, load configuration, or write descriptors.
 * The owner supplies the exact generation and model identities used for ranking;
 * credentials and provider state remain on the owner thread.
 */
export function installProjectEmbeddingSearchBridge(
    snapshot: ProjectEmbeddingRegistrationSnapshot,
    provider: EmbeddingProvider,
): void {
    projectRegistrations.set(snapshot.projectIdentity, {
        projectIdentity: snapshot.projectIdentity,
        sourceDirectory: snapshot.sourceDirectory,
        providerIdentity: snapshot.providerIdentity,
        runtimeFingerprint: snapshot.runtimeFingerprint,
        generation: snapshot.generation,
        searchBackfillAfterId: readSearchBackfillCursor(
            snapshot.projectIdentity,
            snapshot.generation,
        ),
        features: { ...snapshot.features },
        modelId: snapshot.modelId,
        chunkModelId: snapshot.chunkModelId,
        // The bridge is already constructed; never instantiate a provider here.
        config: { provider: "off" },
        provider,
        observationMode: !snapshot.historyEnabled,
    });
}

export function getProjectChunkEmbeddingModelId(projectIdentity: string): string {
    const registration = projectRegistrations.get(projectIdentity);
    return registration && !registration.observationMode ? registration.chunkModelId : "off";
}

export function getProjectEmbeddingMaxInputTokens(projectIdentity: string): number {
    const registration = projectRegistrations.get(projectIdentity);
    const configMax =
        registration?.config && "max_input_tokens" in registration.config
            ? registration.config.max_input_tokens
            : undefined;
    return normalizeCompartmentChunkMaxInputTokens(
        registration?.provider?.maxInputTokens ?? configMax,
    );
}

function getOrCreateProjectProvider(
    registration: ProjectEmbeddingRegistration,
): EmbeddingProvider | null {
    if (registration.providerIdentity === OFF_PROVIDER_IDENTITY || registration.observationMode) {
        return null;
    }
    if (registration.provider) {
        return registration.provider;
    }
    const provider = createProvider(registration.config, {
        projectRoot: registration.sourceDirectory,
        session: `project:${registration.projectIdentity}`,
    });
    registration.provider = provider;
    return provider;
}

export async function embedTextForProject(
    projectIdentity: string,
    text: string,
    signal?: AbortSignal,
    purpose: EmbeddingPurpose = "passage",
): Promise<{
    vector: Float32Array;
    modelId: string;
    chunkModelId: string;
    generation: number;
} | null> {
    const registration = projectRegistrations.get(projectIdentity);
    if (!registration) return null;
    const generation = registration.generation;
    const modelId = registration.modelId;
    const provider = getOrCreateProjectProvider(registration);
    if (!provider) return null;

    const vector = await provider.embed(text, signal, purpose);
    if (!vector || isSynapseEmbeddingTruncated(vector)) return null;

    const current = projectRegistrations.get(projectIdentity);
    if (
        !current ||
        current.generation !== generation ||
        current.runtimeFingerprint !== registration.runtimeFingerprint
    ) {
        return null;
    }

    return { vector, modelId, chunkModelId: registration.chunkModelId, generation };
}

export async function embedBatchForProject(
    projectIdentity: string,
    texts: string[],
    signal?: AbortSignal,
    purpose: EmbeddingPurpose = "passage",
): Promise<{ vectors: (Float32Array | null)[]; modelId: string; generation: number } | null> {
    if (texts.length === 0) {
        const registration = projectRegistrations.get(projectIdentity);
        if (!registration || registration.observationMode) return null;
        return { vectors: [], modelId: registration.modelId, generation: registration.generation };
    }

    const registration = projectRegistrations.get(projectIdentity);
    if (!registration) return null;
    const generation = registration.generation;
    const modelId = registration.modelId;
    const runtimeFingerprint = registration.runtimeFingerprint;
    const provider = getOrCreateProjectProvider(registration);
    if (!provider) return null;

    const vectors = (await provider.embedBatch(texts, signal, purpose)).map((vector) =>
        vector && !isSynapseEmbeddingTruncated(vector) ? vector : null,
    );
    const current = projectRegistrations.get(projectIdentity);
    if (
        !current ||
        current.generation !== generation ||
        current.runtimeFingerprint !== runtimeFingerprint
    ) {
        return null;
    }

    return { vectors, modelId, generation };
}

export async function embedItemsForProject(
    projectIdentity: string,
    items: readonly { id: string; text: string; contentSha256: string }[],
    signal?: AbortSignal,
    db?: Database,
    sessionId = projectIdentity,
): Promise<{ vectors: Map<string, Float32Array>; modelId: string; generation: number } | null> {
    const registration = projectRegistrations.get(projectIdentity);
    if (!registration || registration.observationMode || items.length === 0) return null;
    const generation = registration.generation;
    const modelId = registration.modelId;
    const runtimeFingerprint = registration.runtimeFingerprint;
    const provider = getOrCreateProjectProvider(registration);
    if (!provider) return null;

    const rawConfig = registration.config as unknown as Record<string, unknown>;
    const fingerprint =
        typeof rawConfig.synapse_fingerprint === "string" ? rawConfig.synapse_fingerprint : "";
    const tableEpoch =
        typeof rawConfig.synapse_table_epoch === "number"
            ? rawConfig.synapse_table_epoch
            : undefined;
    const isSynapse =
        registration.providerIdentity.startsWith("synapse:v1:") &&
        fingerprint &&
        tableEpoch !== undefined;
    const ledgerKey = isSynapse
        ? getSynapseBatchRequestKey({
              model: typeof rawConfig.model === "string" ? rawConfig.model : registration.modelId,
              fingerprint,
              tableEpoch,
              items,
          })
        : null;
    if (db && ledgerKey) {
        beginSynapseBatchLedger(db, {
            sessionId,
            projectPath: projectIdentity,
            scope: items[0].id.split(":", 1)[0] as "memory" | "commit" | "chunk",
            manifest: items.map(({ id, contentSha256 }) => ({ id, contentSha256 })),
            requestKey: ledgerKey,
        });
    }

    let vectors: Map<string, Float32Array>;
    try {
        if (provider.embedItems) {
            const returned = await provider.embedItems(items, signal);
            vectors = new Map(
                [...returned].filter(([, vector]) => !isSynapseEmbeddingTruncated(vector)),
            );
        } else {
            const positional = await provider.embedBatch(
                items.map((item) => item.text),
                signal,
                "passage",
            );
            vectors = new Map(
                items.flatMap((item, index) => {
                    const vector = positional[index];
                    return vector && !isSynapseEmbeddingTruncated(vector)
                        ? [[item.id, vector] as const]
                        : [];
                }),
            );
        }
    } catch (error) {
        if (db && ledgerKey) finishSynapseBatchLedger(db, sessionId, ledgerKey, "failed");
        throw error;
    }

    if (db && ledgerKey) {
        finishSynapseBatchLedger(
            db,
            sessionId,
            ledgerKey,
            vectors.size === items.length ? "complete" : "partial",
        );
    }

    const current = projectRegistrations.get(projectIdentity);
    if (
        !current ||
        current.generation !== generation ||
        current.runtimeFingerprint !== runtimeFingerprint
    ) {
        return null;
    }
    return { vectors, modelId, generation };
}

/** Bound requests to avoid timeouts that could trip the circuit breaker also used by search. */
export async function embedItemsWindowBounded(
    projectIdentity: string,
    items: readonly { id: string; text: string; contentSha256: string }[],
    signal?: AbortSignal,
    db?: Database,
    sessionId = projectIdentity,
    options: { stopOnIncompleteSlice?: boolean; maxItemsPerCall?: number } = {},
): Promise<Awaited<ReturnType<typeof embedItemsForProject>>> {
    const maxItemsPerCall = options.maxItemsPerCall ?? MAX_WINDOWS_PER_EMBED_CALL;
    if (items.length <= maxItemsPerCall) {
        return embedItemsForProject(projectIdentity, items, signal, db, sessionId);
    }
    const vectors = new Map<string, Float32Array>();
    let modelId: string | null = null;
    let generation: number | null = null;
    for (let start = 0; start < items.length; start += maxItemsPerCall) {
        const slice = items.slice(start, start + maxItemsPerCall);
        const result = await embedItemsForProject(projectIdentity, slice, signal, db, sessionId);
        if (!result) return null;
        // Publication is atomic per summary: after a missing vector, more requests
        // cannot make it storable. The background drain can still persist complete
        // summaries from a mixed batch, so it retains partial results by default.
        if (options.stopOnIncompleteSlice && slice.some((item) => !result.vectors.has(item.id))) {
            return null;
        }
        if (modelId === null) {
            modelId = result.modelId;
            generation = result.generation;
        } else if (modelId !== result.modelId || generation !== result.generation) {
            return null;
        }
        for (const [id, vector] of result.vectors) vectors.set(id, vector);
    }
    return modelId === null || generation === null ? null : { vectors, modelId, generation };
}

function isUnembeddedMemoryRow(row: unknown): row is UnembeddedMemoryRow {
    if (row === null || typeof row !== "object") return false;
    const candidate = row as Record<string, unknown>;
    return (
        typeof candidate.id === "number" &&
        typeof candidate.content === "string" &&
        typeof candidate.normalized_hash === "string"
    );
}

const UNEMBEDDED_MEMORIES_FOR_PROJECT = `${EMBEDDABLE_MEMORIES_FOR_PROJECT}
      AND NOT EXISTS (
          SELECT 1 FROM memory_embeddings me WHERE me.memory_id = m.id AND me.model_id = ?
      )`;

function getLoadUnembeddedMemoriesStatement(db: Database): PreparedStatement {
    let stmt = loadUnembeddedMemoriesStatements.get(db);
    if (!stmt) {
        stmt = db.prepare(
            `SELECT m.id, m.content, m.normalized_hash ${UNEMBEDDED_MEMORIES_FOR_PROJECT} LIMIT ?`,
        );
        loadUnembeddedMemoriesStatements.set(db, stmt);
    }
    return stmt;
}

export function countUnembeddedMemoriesForProject(db: Database, projectIdentity: string): number {
    const snapshot = getProjectEmbeddingSnapshot(projectIdentity);
    if (!snapshot?.enabled) return 0;
    const row = db
        .prepare(`SELECT COUNT(*) AS count ${UNEMBEDDED_MEMORIES_FOR_PROJECT}`)
        .get(projectIdentity, snapshot.modelId) as { count: number };
    return row.count;
}

/**
 * Why one embedding batch for a project's memories ended the way it did.
 *
 * A count alone cannot carry this: "embedded nothing" means the work is finished in only
 * one of these cases (`done`). A caller that records progress, such as the single-store
 * watermark drain, must not treat an outage or a disabled provider as finished work.
 */
export type EmbedMemoriesOutcome =
    /** Embedding is not enabled for this project, so nothing was attempted. */
    | { kind: "disabled" }
    /** No active or permanent memory in this project is missing a vector for the current model. */
    | { kind: "done" }
    /** A batch ran; `count` rows were saved. More rows may still be pending. */
    | { kind: "embedded"; count: number; missingCount?: number }
    /** A busy host deferred the batch, or the provider produced no result. */
    | { kind: "unavailable"; reason: "busy" | "provider"; missingCount?: number }
    /** The provider call threw. The error has already been logged. */
    | { kind: "failed"; error: unknown };

export async function embedUnembeddedMemoriesForProject(
    db: Database,
    projectIdentity: string,
    batchSize = 10,
): Promise<number> {
    const outcome = await embedUnembeddedMemoriesForProjectOutcome(db, projectIdentity, batchSize);
    return outcome.kind === "embedded" ? outcome.count : 0;
}

/** Embed one batch of a project's unembedded memories and say why it ended. */
export async function embedUnembeddedMemoriesForProjectOutcome(
    db: Database,
    projectIdentity: string,
    batchSize = 10,
): Promise<EmbedMemoriesOutcome> {
    if (isEmbeddingHostBusy()) return { kind: "unavailable", reason: "busy" };
    const snapshot = getProjectEmbeddingSnapshot(projectIdentity);
    if (!snapshot?.enabled) return { kind: "disabled" };

    const normalizedBatchSize = Math.max(1, Math.floor(batchSize));
    const rows = getLoadUnembeddedMemoriesStatement(db).all(
        projectIdentity,
        snapshot.modelId,
        normalizedBatchSize,
    );
    const memories = rows.filter(isUnembeddedMemoryRow);
    if (memories.length === 0) return { kind: "done" };
    // A full batch cannot tell us whether more memories are missing.
    const backlog = rows.length < normalizedBatchSize ? { missingCount: rows.length } : {};

    try {
        const result = await embedItemsForProject(
            projectIdentity,
            memories.map((memory) => ({
                id: `memory:${memory.id}`,
                text: memory.content,
                contentSha256: contentSha256(memory.content),
            })),
            undefined,
            db,
            projectIdentity,
        );
        if (!result) return { kind: "unavailable", reason: "provider", ...backlog };

        let embeddedCount = 0;
        db.transaction(() => {
            for (const memory of memories) {
                const embedding = result.vectors.get(`memory:${memory.id}`);
                if (!embedding) continue;
                if (
                    saveEmbeddingIfHashMatches(
                        db,
                        memory.id,
                        embedding,
                        result.modelId,
                        memory.normalized_hash,
                    )
                ) {
                    embeddedCount += 1;
                }
            }
        }).immediate();
        enqueueShadowEmbeddingItems(
            projectIdentity,
            "memory",
            memories
                .filter((memory) => result.vectors.has(`memory:${memory.id}`))
                .map((memory) => String(memory.id)),
        );
        return { kind: "embedded", count: embeddedCount, ...(embeddedCount === 0 ? backlog : {}) };
    } catch (error) {
        const missing =
            backlog.missingCount === undefined ? "" : ` (${backlog.missingCount} missing at check)`;
        log(
            `[magic-context] proactive memory embedding failed for project ${projectIdentity}${missing}:`,
            error,
        );
        return { kind: "failed", error };
    }
}

/** Drain a single batch of unembedded commits. Returns how many embedded. */
async function embedCommitBatch(
    db: Database,
    projectIdentity: string,
    batchSize: number,
): Promise<number> {
    const snapshot = getProjectEmbeddingSnapshot(projectIdentity);
    if (!snapshot?.gitCommitEnabled) return 0;
    const commits = loadUnembeddedCommits(
        db,
        projectIdentity,
        snapshot.modelId,
        Math.max(1, Math.floor(batchSize)),
    );
    if (commits.length === 0) return 0;

    const result = await embedItemsForProject(
        projectIdentity,
        commits.map((commit) => ({
            id: `commit:${commit.sha}`,
            text: commit.message,
            contentSha256: contentSha256(commit.message),
        })),
        undefined,
        db,
        projectIdentity,
    );
    if (!result) return 0;

    let embeddedCount = 0;
    db.transaction(() => {
        for (const commit of commits) {
            const embedding = result.vectors.get(`commit:${commit.sha}`);
            if (!embedding) continue;
            saveCommitEmbedding(db, commit.sha, embedding, result.modelId);
            embeddedCount += 1;
        }
    }).immediate();
    enqueueShadowEmbeddingItems(
        projectIdentity,
        "commit",
        commits
            .filter((commit) => result.vectors.has(`commit:${commit.sha}`))
            .map((commit) => commit.sha),
    );
    return embeddedCount;
}

/**
 * Drain a project's unembedded-commit backlog, coordinated across processes.
 *
 * Drains pure backlogs (indexed commits with no embedding row). The dream-timer
 * git-sweep embeds new commits from `git log` but skips backlog drain when
 * `embedded=0`; this path runs after each sweep (ignoreCooldown lease) so
 * pre-existing backlogs clear. Every plugin process runs this
 * on its dream-timer tick, so without coordination N processes hammer the
 * embedding provider with the same commits. We take the shared git-sweep lease
 * (mutual exclusion) per identity — but with `ignoreCooldown`, because a
 * backlog must keep draining every tick until empty and must not be blocked by
 * the cooldown the dream-timer sweep advances. We release without marking
 * success so the two paths' cooldown tracking stays independent.
 */
export async function drainCommitBacklogForProject(
    db: Database,
    projectIdentity: string,
    deadline: number,
): Promise<number> {
    const snapshot = getProjectEmbeddingSnapshot(projectIdentity);
    if (!snapshot?.gitCommitEnabled) return 0;

    const holderId = `embed-sweep-${randomUUID()}`;
    const lease = acquireGitSweepLease(db, projectIdentity, holderId, { ignoreCooldown: true });
    if (!lease.acquired) {
        // Another process is sweeping/draining this identity — skip cleanly.
        return 0;
    }

    let total = 0;
    let leaseLost = false;
    const renewal = inRootAsyncContext(() =>
        setInterval(() => {
            try {
                if (!renewGitSweepLease(db, projectIdentity, holderId)) leaseLost = true;
            } catch {
                // A transient database error leaves the current TTL in force.
            }
        }, SESSION_EMBED_LEASE_RENEWAL_MS),
    );
    (renewal as { unref?: () => void }).unref?.();
    try {
        while (
            !leaseLost &&
            !isEmbeddingHostBusy() &&
            Date.now() < deadline &&
            total < COMMIT_DRAIN_MAX_PER_SWEEP
        ) {
            const embedded = await embedCommitBatch(db, projectIdentity, COMMIT_DRAIN_BATCH_SIZE);
            if (!renewGitSweepLease(db, projectIdentity, holderId)) leaseLost = true;
            if (leaseLost || embedded === 0) break;
            total += embedded;
            if (embedded < COMMIT_DRAIN_BATCH_SIZE) break; // partial batch = drained
        }
    } finally {
        clearInterval(renewal);
        releaseGitSweepLease(db, projectIdentity, holderId);
    }
    return total;
}

async function embedCompartmentChunkBatch(
    db: Database,
    projectIdentity: string,
    batchSize: number,
    signal?: AbortSignal,
): Promise<number> {
    const snapshot = getProjectEmbeddingSnapshot(projectIdentity);
    if (!snapshot?.historyEnabled || snapshot.chunkModelId === "off") return 0;

    repairMisScopedCompartmentChunkEmbeddingsForProject(db, projectIdentity);
    const priorModels = db.prepare(`SELECT COUNT(*) AS total,
        COALESCE(MAX(model_id = ?), 0) AS current
        FROM compartment_chunk_embeddings WHERE compartment_id = ?`);
    const candidates = await loadUnembeddedCompartmentChunkCandidatesPolite(
        db,
        projectIdentity,
        snapshot.chunkModelId,
        batchSize,
        getProjectEmbeddingMaxInputTokens(projectIdentity),
        true,
        (candidate) => {
            const activity = activeEmbeddingSessions.get(candidate.sessionId);
            if (
                activity?.project === projectIdentity &&
                activity.model === snapshot.chunkModelId &&
                !embedPauseBySession.has(candidate.sessionId)
            )
                return true;
            const prior = priorModels.get(snapshot.chunkModelId, candidate.id) as {
                total: number;
                current: number;
            };
            // Failed first-time publication remains project-wide catch-up work.
            // Only replacement of old-model-only history requires an active session.
            return prior.total === 0 || prior.current !== 0;
        },
    );
    if (candidates.length === 0) return 0;
    // Passive sweep ignores `failed`/`noWork` — it's bounded per tick and re-runs
    // on the next sweep; the session drain is the path that tracks them.
    const { embedded } = await embedCandidateChunkBatch(
        db,
        projectIdentity,
        snapshot.chunkModelId,
        candidates,
        signal,
    );
    return embedded;
}

function getLastEmbeddingFailureForProject(projectIdentity: string): EmbeddingFailure | null {
    const registration = projectRegistrations.get(projectIdentity);
    return registration?.provider?.getLastFailureReason?.() ?? null;
}

interface CandidateChunkBatchResult {
    /** Compartments fully embedded + persisted this call. */
    embedded: number;
    /** Candidates that yielded NO embeddable work (empty canonical text or
     *  windows already current) — they are not failures and the session drain
     *  must skip past them rather than re-select them forever. */
    noWork: number[];
    /** Candidates the provider could not embed this call even after retries
     *  (returned no/partial vectors). NOT permanent: excluded for the rest of
     *  THIS run so the cursor advances, but re-attempted on a future run. */
    failed: number[];
    /** Classified reasons from failed provider attempts in this batch. */
    failureReasons: EmbeddingFailure[];
}

/** Embed + persist chunk vectors for an already-selected candidate batch.
 *  Shared by the project-wide passive drain and the session-scoped on-demand
 *  backfill. Provider calls are sub-batched by window count
 *  (`MAX_WINDOWS_PER_EMBED_CALL`) so a single large compartment (or a big
 *  `batchSize`) can't build one enormous payload tensor. Each compartment is the
 *  atomic persist unit — its windows are never split across provider calls. */
async function embedCandidateChunkBatch(
    db: Database,
    projectIdentity: string,
    modelId: string,
    candidates: CompartmentChunkBackfillCandidate[],
    signal?: AbortSignal,
    writer?: ReturnType<typeof createChunkEmbeddingWriter>,
): Promise<CandidateChunkBatchResult> {
    const noWork: number[] = [];
    const failed: number[] = [];
    const failureReasons: EmbeddingFailure[] = [];
    if (candidates.length === 0) return { embedded: 0, noWork, failed, failureReasons };
    const maxInputTokens = getProjectEmbeddingMaxInputTokens(projectIdentity);

    type Prepared = {
        candidate: CompartmentChunkBackfillCandidate;
        windows: ReturnType<typeof chunkCanonicalText>;
        windowSourceKey: string;
    };
    const prepared: Prepared[] = [];
    for (const candidate of candidates) {
        await new Promise<void>((resolve) => setTimeout(resolve, 0));
        // Raw-span text first; fall back to the compartment's summary (title+p1)
        // when the span has no indexable content (notification/tool-only beat),
        // so such compartments still get a real embedding row instead of being
        // re-counted as "remaining" forever (the desktop auto-embed loop).
        const mappedText = buildCanonicalChunkTextFromFts(
            db,
            candidate.sessionId,
            candidate.startMessage,
            candidate.endMessage,
        );
        if (mappedText === null) continue;
        const canonicalText = mappedText || buildCompartmentSummaryFallbackText(db, candidate.id);
        if (canonicalText.length === 0) {
            if (writer) await writer.backoff(candidate, projectIdentity, modelId);
            else recordChunkEmbedBackoff(db, candidate, projectIdentity, modelId);
            noWork.push(candidate.id);
            continue;
        }
        const windows = chunkCanonicalText(
            canonicalText,
            candidate.startMessage,
            candidate.endMessage,
            maxInputTokens,
        );
        if (
            windows.length === 0 ||
            chunkEmbeddingWindowsAreCurrent(db, candidate.id, modelId, windows, projectIdentity)
        ) {
            noWork.push(candidate.id);
            continue;
        }
        prepared.push({
            candidate,
            windows,
            windowSourceKey: chunkWindowSourceKey(
                canonicalText,
                candidate.startMessage,
                candidate.endMessage,
                maxInputTokens,
            ),
        });
    }

    if (prepared.length === 0) return { embedded: 0, noWork, failed, failureReasons };

    // Embed the prepared compartments in sub-batches bounded by window count so
    // the per-call payload (and the provider's padded tensor / JSON body) stays
    // bounded regardless of how many windows a single compartment produced.
    let embedded = 0;
    let i = 0;
    while (i < prepared.length) {
        if (signal?.aborted) break;
        const slice: Prepared[] = [];
        let windowCount = 0;
        // Always include at least one compartment, even if it alone exceeds the
        // cap (a single very large compartment must still be embeddable).
        do {
            const item = prepared[i];
            slice.push(item);
            windowCount += item.windows.length;
            i += 1;
        } while (
            i < prepared.length &&
            windowCount + prepared[i].windows.length <= MAX_WINDOWS_PER_EMBED_CALL
        );

        const items = slice.flatMap((item) =>
            item.windows.map((window) => ({
                id: `chunk:${item.candidate.id}:${window.windowIndex}`,
                text: window.text,
                contentSha256: contentSha256(window.text),
            })),
        );

        // Retry the provider call a few times with backoff. The provider returns
        // null / all-null on failure (never throws), while its optional classified
        // reason is retained separately for the final command summary. We can also
        // time it: a fast failure (refused connection, 400, brief blip) is worth a
        // quick retry; a SLOW failure means the request hit
        // the provider's HTTP timeout, and re-sending the identical (too-big/too-
        // slow) payload would just burn another full timeout. So retry only when
        // the prior attempt failed FAST. With MAX_WINDOWS_PER_EMBED_CALL=2 a
        // healthy call returns in ~seconds, so this threshold cleanly separates a
        // transient blip from a genuine timeout.
        // Track WHICH compartments of the slice actually persisted (not just a
        // count). A provider can return vectors for some inputs in a call but not
        // others; with a count-only check, a partial-success slice would break the
        // retry loop AND skip the failed-marking, leaving the non-persisted
        // compartment neither saved nor excluded — so it gets re-queried (and
        // re-sent) every iteration until it's the last candidate. Tracking ids
        // lets us mark every NON-persisted item as failed regardless of partial
        // success, so the cursor advances past it (retried next run).
        const persistedIds = new Set<number>();
        for (let attempt = 0; attempt < EMBED_SLICE_RETRY_ATTEMPTS; attempt++) {
            if (signal?.aborted) break;
            await new Promise<void>((resolve) => setTimeout(resolve, 15));
            let result: Awaited<ReturnType<typeof embedItemsForProject>> = null;
            const attemptStart = Date.now();
            try {
                // Sub-batch the provider call by window count so the per-request
                // payload stays bounded even when a SINGLE compartment contributed
                // more than MAX_WINDOWS_PER_EMBED_CALL windows (e.g. a huge file
                // dump split into many sub-windows by chunkCanonicalText). Without
                // this, the slice builder's "always include at least one
                // compartment" rule could hand the provider one enormous text array
                // in a single HTTP call, defeating the payload bound and risking
                // provider timeouts/rejections (PR #207 review).
                result = await embedItemsWindowBounded(projectIdentity, items, signal, db);
            } catch (error) {
                log("[magic-context] failed to proactively embed compartment chunks:", error);
            }
            if (signal?.aborted) break;
            if (!result || result.vectors.size === 0) {
                const failure = getLastEmbeddingFailureForProject(projectIdentity);
                if (failure) failureReasons.push(failure);
            }
            if (result) {
                let writeSliceStarted = performance.now();
                for (const item of slice) {
                    if (
                        signal?.aborted ||
                        getProjectChunkEmbeddingModelId(projectIdentity) !== modelId
                    )
                        break;
                    if (persistedIds.has(item.candidate.id)) continue;
                    const vectors = item.windows.map((window) =>
                        result.vectors.get(`chunk:${item.candidate.id}:${window.windowIndex}`),
                    );
                    if (vectors.length !== item.windows.length || vectors.some((v) => !v)) {
                        continue;
                    }
                    const rows: SaveCompartmentChunkEmbeddingInput[] = item.windows.map(
                        (window, index) => ({
                            compartmentId: item.candidate.id,
                            sessionId: item.candidate.sessionId,
                            projectPath: projectIdentity,
                            window,
                            modelId,
                            vector: vectors[index] as Float32Array,
                        }),
                    );
                    if (writer) await writer.replace(rows, item.windowSourceKey);
                    else replaceCompartmentChunkEmbeddings(db, rows, item.windowSourceKey);
                    persistedIds.add(item.candidate.id);
                    enqueueShadowEmbeddingItems(projectIdentity, "chunk", [
                        String(item.candidate.id),
                    ]);
                    if (performance.now() - writeSliceStarted >= 35) {
                        await new Promise<void>((resolve) => setTimeout(resolve, 0));
                        writeSliceStarted = performance.now();
                    }
                }
            }
            if (persistedIds.size === slice.length) break; // whole slice done
            // Partial success: don't retry (would re-send the persisted items); the
            // non-persisted ones are marked failed below and retried next run.
            if (persistedIds.size > 0) break;
            // Don't retry a SLOW failure: it timed out, so the same payload will
            // just time out again. Mark failed and move on (retried next run).
            if (Date.now() - attemptStart >= EMBED_SLOW_FAILURE_NO_RETRY_MS) break;
            if (attempt < EMBED_SLICE_RETRY_ATTEMPTS - 1) {
                await new Promise((resolve) =>
                    setTimeout(resolve, EMBED_SLICE_RETRY_BASE_MS * 2 ** attempt),
                );
            }
        }

        embedded += persistedIds.size;
        // Every slice compartment that did NOT persist (full OR partial failure):
        // record as failed (not no-work) so the drain advances past it this run
        // and retries it next run, rather than re-selecting it every iteration.
        // Skip on abort — those simply didn't get their turn and re-queue naturally.
        if (!signal?.aborted) {
            for (const item of slice) {
                if (!persistedIds.has(item.candidate.id)) {
                    if (writer) await writer.backoff(item.candidate, projectIdentity, modelId);
                    else recordChunkEmbedBackoff(db, item.candidate, projectIdentity, modelId);
                    failed.push(item.candidate.id);
                }
            }
        }
    }
    return { embedded, noWork, failed, failureReasons };
}

async function drainCompartmentChunkBacklogForProject(
    db: Database,
    projectIdentity: string,
    deadline: number,
): Promise<number> {
    const snapshot = getProjectEmbeddingSnapshot(projectIdentity);
    if (!snapshot?.historyEnabled) return 0;

    const holderId = `chunk-embed-sweep-${randomUUID()}`;
    const lease = acquireGitSweepLease(db, projectIdentity, holderId, { ignoreCooldown: true });
    if (!lease.acquired) {
        return 0;
    }

    let total = 0;
    let leaseLost = false;
    const drainAbort = new AbortController();
    // Leave rate-limited rows for the next sweep instead of holding this lease
    // beyond its wall-clock budget while waiting for a provider cooldown.
    const deadlineTimer = setTimeout(() => drainAbort.abort(), Math.max(0, deadline - Date.now()));
    (deadlineTimer as { unref?: () => void }).unref?.();
    const renewal = inRootAsyncContext(() =>
        setInterval(() => {
            try {
                if (!renewGitSweepLease(db, projectIdentity, holderId)) leaseLost = true;
            } catch {
                // A transient database error leaves the current TTL in force.
            }
        }, SESSION_EMBED_LEASE_RENEWAL_MS),
    );
    (renewal as { unref?: () => void }).unref?.();
    try {
        while (
            !leaseLost &&
            !drainAbort.signal.aborted &&
            !isEmbeddingHostBusy() &&
            Date.now() < deadline &&
            total < CHUNK_DRAIN_MAX_PER_SWEEP
        ) {
            const embedded = await embedCompartmentChunkBatch(
                db,
                projectIdentity,
                CHUNK_DRAIN_BATCH_SIZE,
                drainAbort.signal,
            );
            if (!renewGitSweepLease(db, projectIdentity, holderId)) leaseLost = true;
            if (leaseLost || embedded === 0) break;
            total += embedded;
            if (embedded < CHUNK_DRAIN_BATCH_SIZE) break;
        }
    } finally {
        clearTimeout(deadlineTimer);
        clearInterval(renewal);
        releaseGitSweepLease(db, projectIdentity, holderId);
    }
    return total;
}

export async function embedUnembeddedCompartmentChunksForProject(
    db: Database,
    projectIdentity: string,
): Promise<number> {
    return drainCompartmentChunkBacklogForProject(
        db,
        projectIdentity,
        Date.now() + SWEEP_MAX_WALL_CLOCK_MS,
    );
}

export interface SessionChunkBackfillProgress {
    /** Compartments fully embedded so far this run. */
    embedded: number;
    /** Total compartments that needed embedding when the run started. */
    total: number;
}

export type SessionChunkBackfillOutcome =
    | { status: "done"; embedded: number; total: number; failed: number }
    | { status: "nothing"; embedded: 0; total: 0 }
    | { status: "disabled"; embedded: 0; total: 0 }
    | { status: "busy"; embedded: 0; total: number }
    | { status: "aborted"; embedded: number; total: number; failed: number }
    // Some candidates could not be embedded this run (provider returned no
    // vectors for them after retries) and were not skippable no-work rows —
    // surfaced so the command can tell the user it stopped early (with how many
    // failed) instead of falsely "done". `remaining` is still-embeddable count.
    | {
          status: "stalled";
          embedded: number;
          total: number;
          remaining: number;
          failed: number;
          failure?: EmbeddingFailure;
      };

/**
 * Backfill ALL un-embedded compartment chunks for ONE session in a single run
 * (the `/ctx-embed-history` command path), oldest-first so progress fills
 * chronologically. Unlike the passive project drain this has no per-sweep cap —
 * the user asked for the whole session — but it still runs under the per-project
 * embedding coordinator lease (mutual exclusion with the passive sweep + sibling
 * processes) and yields between batches so an 8-core MiniLM burst stays
 * interruptible. Idempotent + resumable via chunk_hash; re-running embeds only
 * what's still missing.
 */
export async function embedSessionCompartmentChunks(
    db: Database,
    projectIdentity: string,
    sessionId: string,
    options?: {
        signal?: AbortSignal;
        onProgress?: (p: SessionChunkBackfillProgress) => void;
        batchSize?: number;
        /** Active-session catch-up delays busy batches instead of abandoning the drain. */
        automatic?: boolean;
        /** Shared only by the recursive worker-backed automatic run. */
        databaseWorker?: NonNullable<ReturnType<typeof createChunkEmbeddingWriter>>;
    },
): Promise<SessionChunkBackfillOutcome> {
    const snapshot = getProjectEmbeddingSnapshot(projectIdentity);
    if (!snapshot?.historyEnabled || snapshot.chunkModelId === "off") {
        return { status: "disabled", embedded: 0, total: 0 };
    }
    if (options?.automatic && !options.databaseWorker) {
        const worker = createChunkEmbeddingWriter(db);
        if (worker) {
            try {
                return await embedSessionCompartmentChunks(db, projectIdentity, sessionId, {
                    ...options,
                    databaseWorker: worker,
                });
            } finally {
                await worker.close();
            }
        }
    }
    const writer = options?.databaseWorker ?? null;
    // The session command path resolves this identity from the host session;
    // persist it before counting so stale rows under another project cannot make
    // this session look already embedded forever.
    if (writer) await writer.project(projectIdentity, sessionId);
    else recordSessionProjectIdentity(db, sessionId, projectIdentity);
    const maxInputTokens = getProjectEmbeddingMaxInputTokens(projectIdentity);
    const total = writer
        ? await writer.count(projectIdentity, sessionId, snapshot.chunkModelId, maxInputTokens)
        : await countUnembeddedSessionCompartmentsPolite(
              db,
              projectIdentity,
              sessionId,
              snapshot.chunkModelId,
              maxInputTokens,
          );

    const holderId = `session-embed-${randomUUID()}`;
    const lease = writer
        ? await writer.acquire(projectIdentity, holderId)
        : acquireGitSweepLease(db, projectIdentity, holderId, { ignoreCooldown: true });
    if (!lease.acquired) return { status: "busy", embedded: 0, total };

    // Unbounded run → renew the lease before the TTL lapses so a sibling process
    // or the passive sweep can't acquire the "expired" lease mid-run (mirrors the
    // git sweep's renewal loop). Cleared in finally.
    let leaseLost = false;
    const drainAbort = new AbortController();
    const forwardCallerAbort = (): void => drainAbort.abort();
    if (options?.signal?.aborted) drainAbort.abort();
    else options?.signal?.addEventListener("abort", forwardCallerAbort, { once: true });
    const renewal = inRootAsyncContext(() =>
        setInterval(async () => {
            try {
                if (
                    !(writer
                        ? await writer.renew(projectIdentity, holderId)
                        : renewGitSweepLease(db, projectIdentity, holderId))
                ) {
                    leaseLost = true;
                    drainAbort.abort();
                }
            } catch {
                /* best-effort; the current lease remains valid until its TTL */
            }
        }, SESSION_EMBED_LEASE_RENEWAL_MS),
    );
    (renewal as { unref?: () => void }).unref?.();

    const batchSize = Math.max(1, options?.batchSize ?? CHUNK_DRAIN_BATCH_SIZE);
    // Compartments that produced no embeddable work (empty canonical text /
    // already-current windows) accumulate here and are excluded from subsequent
    // candidate queries, so one un-embeddable old compartment can't block the
    // oldest-first cursor from reaching newer ones (no infinite re-select).
    const skipIds: number[] = [];
    // Compartments the provider couldn't embed THIS run (after retries). Excluded
    // so the cursor advances past them and the drain finishes the rest, but NOT
    // persisted as skip — a future run re-attempts them.
    const failedIds: number[] = [];
    let embedded = 0;
    let aborted = false;
    let providerDown = false;
    let consecutiveFailedBatches = 0;
    const failureReasons: EmbeddingFailure[] = [];
    try {
        options?.onProgress?.({ embedded, total });
        // Re-query each iteration (rather than pre-loading all candidates) so
        // newly-published compartments mid-run are picked up and chunk_hash dedup
        // is re-checked against fresh state. `total` is the start-of-run
        // denominator; `embedded` is clamped to it in the callback in case the
        // historian published mid-run.
        for (;;) {
            if (
                leaseLost ||
                drainAbort.signal.aborted ||
                (!options?.automatic && isEmbeddingHostBusy()) ||
                getProjectEmbeddingSnapshot(projectIdentity)?.generation !== snapshot.generation
            ) {
                aborted = true;
                break;
            }
            // An active agent can stay busy for hours. Give host work a gap before
            // each eight-compartment batch, but do not require a global idle event
            // that may never arrive. Provider calls still send at most two chunk
            // texts each, using the existing token budget per chunk.
            if (options?.automatic && isEmbeddingHostBusy()) {
                await new Promise<void>((resolve) => setTimeout(resolve, 100));
                if (drainAbort.signal.aborted) {
                    aborted = true;
                    break;
                }
            }
            const candidates = writer
                ? await writer.candidates(
                      projectIdentity,
                      sessionId,
                      snapshot.chunkModelId,
                      batchSize,
                      [...skipIds, ...failedIds],
                      maxInputTokens,
                  )
                : await loadUnembeddedSessionChunkCandidatesPolite(
                      db,
                      projectIdentity,
                      sessionId,
                      snapshot.chunkModelId,
                      batchSize,
                      [...skipIds, ...failedIds],
                      maxInputTokens,
                      true,
                  );
            if (candidates.length === 0) break;
            const {
                embedded: n,
                noWork,
                failed,
                failureReasons: batchFailureReasons,
            } = await embedCandidateChunkBatch(
                db,
                projectIdentity,
                snapshot.chunkModelId,
                candidates,
                drainAbort.signal,
                writer,
            );
            if (
                leaseLost ||
                !(writer
                    ? await writer.renew(projectIdentity, holderId)
                    : renewGitSweepLease(db, projectIdentity, holderId))
            ) {
                leaseLost = true;
                drainAbort.abort();
                aborted = true;
                break;
            }
            // Keep the provider's classified failure evidence for the final command
            // summary. Each failed slice can retry, so the dominant reason is chosen
            // only after the drain has observed every attempted batch.
            failureReasons.push(...batchFailureReasons);
            // Record no-work candidates so the next query advances past them.
            for (const id of noWork) skipIds.push(id);
            // Record this-run failures so the cursor advances; retried next run.
            for (const id of failed) failedIds.push(id);

            // Circuit breaker: a batch that made zero forward progress and had no
            // skippable no-work rows is an all-failed batch. A few in a row means
            // the provider is down — stop instead of grinding every remaining
            // compartment through retries against a dead endpoint.
            if (n === 0 && noWork.length === 0) {
                consecutiveFailedBatches += 1;
                if (consecutiveFailedBatches >= MAX_CONSECUTIVE_FAILED_BATCHES) {
                    providerDown = true;
                    break;
                }
            } else {
                consecutiveFailedBatches = 0;
            }

            embedded += n;
            options?.onProgress?.({ embedded: Math.min(embedded, total), total });
            // Yield to the event loop so the burst stays interruptible and the
            // host process can serve other work between batches.
            await new Promise((resolve) => setTimeout(resolve, 15));
        }
    } finally {
        clearInterval(renewal);
        options?.signal?.removeEventListener("abort", forwardCallerAbort);
        try {
            if (writer) await writer.release(projectIdentity, holderId);
            else releaseGitSweepLease(db, projectIdentity, holderId);
        } catch (error) {
            // A release-time SQLite error (e.g. lock contention) must not mask the
            // drain's own result/throw. The lease TTL-expires on its own.
            log("[magic-context] embed drain: lease release failed (will TTL-expire):", error);
        }
    }
    if (total === 0) return { status: "nothing", embedded: 0, total: 0 };
    if (aborted) return { status: "aborted", embedded, total, failed: failedIds.length };
    // Either the provider went down (circuit broke) or some compartments failed
    // their retries but the rest drained. Count what's genuinely still embeddable
    // (excludes already-embedded rows; no-work skips are permanently empty-text
    // compartments, not a stall).
    if (providerDown || failedIds.length > 0) {
        const remaining = Math.max(
            failedIds.length,
            (writer
                ? await writer.count(
                      projectIdentity,
                      sessionId,
                      snapshot.chunkModelId,
                      maxInputTokens,
                  )
                : await countUnembeddedSessionCompartmentsPolite(
                      db,
                      projectIdentity,
                      sessionId,
                      snapshot.chunkModelId,
                      maxInputTokens,
                  )) - skipIds.length,
        );
        if (remaining > 0) {
            return {
                status: "stalled",
                embedded,
                total,
                remaining,
                failed: failedIds.length,
                failure: dominantEmbeddingFailure(failureReasons),
            };
        }
    }
    return { status: "done", embedded, total, failed: failedIds.length };
}

export interface EmbeddingCoverageStatus {
    /** Whether embedding is active at all for this project. */
    enabled: boolean;
    /** Friendly configured model name, or "off"/"disabled". */
    model: string;
    /** Configured provider kind ("local" / "openai-compatible" / "ollama" / "off"). */
    provider: string;
    /** Live Synapse lane capabilities, when Synapse is active. */
    synapseDescriptor?: SynapseLaneDescriptor;
    /** This session's compartment-chunk coverage. */
    session: { embedded: number; total: number };
    /** Project-wide active and permanent memory coverage. `memoryEnabled: false` means memory
     *  is turned off, so no memory rows are embedded. */
    memories: { embedded: number; total: number; memoryEnabled?: boolean };
    /** Project-wide git-commit coverage (only meaningful when gitEnabled). */
    commits: { embedded: number; total: number; gitEnabled: boolean };
    /** Durable write-side reasons for current shadow scopes that stopped without progress. */
    shadowBackfillStalls: ShadowBackfillStall[];
}

/**
 * Gather the embedding-coverage status for `/ctx-embed` (no-arg): which model is
 * active, and how much of this session's history / the project's memories /
 * git commits are embedded under it. Pure reads — no provider calls.
 */
export function getEmbeddingCoverageStatus(
    db: Database,
    projectIdentity: string,
    sessionId: string,
): EmbeddingCoverageStatus {
    const snapshot = getProjectEmbeddingSnapshot(projectIdentity);
    if (!snapshot?.historyEnabled || snapshot.chunkModelId === "off") {
        return {
            enabled: false,
            model: snapshot?.model ?? "off",
            provider: snapshot?.provider ?? "off",
            ...(snapshot?.synapseDescriptor
                ? { synapseDescriptor: snapshot.synapseDescriptor }
                : {}),
            session: { embedded: 0, total: 0 },
            memories: { embedded: 0, total: 0 },
            commits: { embedded: 0, total: 0, gitEnabled: false },
            shadowBackfillStalls: listShadowBackfillStalls(db, projectIdentity),
        };
    }
    const session = countSessionCompartmentEmbedCoverage(
        db,
        projectIdentity,
        sessionId,
        snapshot.chunkModelId,
        getProjectEmbeddingMaxInputTokens(projectIdentity),
    );
    // With memory off, memory rows are never embedded, so their coverage is
    // reported as off rather than as a backlog that will never drain.
    const memories = snapshot.enabled
        ? getMemoryEmbedCoverage(db, projectIdentity, snapshot.modelId)
        : { embedded: 0, total: 0, memoryEnabled: false };
    const gitEnabled = snapshot.gitCommitEnabled;
    const commits = gitEnabled
        ? {
              embedded: countEmbeddedCommits(db, projectIdentity, snapshot.modelId),
              total: getCommitCount(db, projectIdentity),
              gitEnabled: true,
          }
        : { embedded: 0, total: 0, gitEnabled: false };
    return {
        enabled: true,
        model: snapshot.model,
        provider: snapshot.provider,
        ...(snapshot.synapseDescriptor ? { synapseDescriptor: snapshot.synapseDescriptor } : {}),
        session,
        memories,
        commits,
        shadowBackfillStalls: listShadowBackfillStalls(db, projectIdentity),
    };
}

// Automatic embedding only needs this session's history coverage, not status
// for project memories, commits or secondary embedding providers. The caller
// defers it until after the message transform; counting yields between groups
// of compartments so a cold session does not block one long host turn.
export async function getAutoEmbeddingSessionCoverage(
    db: Database,
    projectIdentity: string,
    sessionId: string,
): Promise<{ enabled: boolean; embedded: number; total: number }> {
    const snapshot = getProjectEmbeddingSnapshot(projectIdentity);
    if (!snapshot?.historyEnabled || snapshot.chunkModelId === "off") {
        return { enabled: false, embedded: 0, total: 0 };
    }
    const coverage = await countSessionCompartmentEmbedCoveragePolite(
        db,
        projectIdentity,
        sessionId,
        snapshot.chunkModelId,
        getProjectEmbeddingMaxInputTokens(projectIdentity),
    );
    return { enabled: true, ...coverage };
}

export async function sweepAllRegisteredProjects(
    db: Database,
    batchSize = 10,
): Promise<{
    memoriesEmbedded: number;
    commitsEmbedded: number;
    chunksEmbedded: number;
    perProject: Map<string, { memories: number; commits: number; chunks: number }>;
}> {
    if (projectSweepInProgress || isEmbeddingHostBusy()) {
        log("[magic-context] project embedding sweep already in progress, skipping this tick");
        return {
            memoriesEmbedded: 0,
            commitsEmbedded: 0,
            chunksEmbedded: 0,
            perProject: new Map(),
        };
    }

    projectSweepInProgress = true;
    const startedAt = Date.now();
    const deadline = startedAt + SWEEP_MAX_WALL_CLOCK_MS;
    const perProject = new Map<string, { memories: number; commits: number; chunks: number }>();
    let memoriesEmbedded = 0;
    let commitsEmbedded = 0;
    let chunksEmbedded = 0;

    try {
        for (const projectIdentity of projectRegistrations.keys()) {
            let memories = 0;
            let commits = 0;
            let chunks = 0;
            let consecutiveEmpty = 0;

            while (Date.now() < deadline && !isEmbeddingHostBusy()) {
                const count = await embedUnembeddedMemoriesForProject(
                    db,
                    projectIdentity,
                    batchSize,
                );
                if (count === 0) {
                    consecutiveEmpty += 1;
                    if (consecutiveEmpty >= SWEEP_MAX_CONSECUTIVE_EMPTY) break;
                    break;
                }
                consecutiveEmpty = 0;
                memories += count;
                memoriesEmbedded += count;
                if (count < batchSize) break;
            }

            if (Date.now() < deadline) {
                commits = await drainCommitBacklogForProject(db, projectIdentity, deadline);
                commitsEmbedded += commits;
            }

            if (Date.now() < deadline) {
                chunks = await drainCompartmentChunkBacklogForProject(
                    db,
                    projectIdentity,
                    deadline,
                );
                chunksEmbedded += chunks;
            }

            perProject.set(projectIdentity, { memories, commits, chunks });
            if (Date.now() >= deadline) break;
        }
    } finally {
        projectSweepInProgress = false;
    }

    return { memoriesEmbedded, commitsEmbedded, chunksEmbedded, perProject };
}

export function _setTestProviderFactoryForProject(
    factory: ((config: EmbeddingConfig) => EmbeddingProvider | null) | null,
): void {
    testProviderFactory = factory;
}

export function _setShadowBackfillNowForTests(now: (() => number) | null): void {
    shadowBackfillNow = now ?? (() => Date.now());
}

export function _getShadowOverflowOwnersForTests(projectIdentity: string, scope: ShadowScope) {
    const deferred = deferredShadowScopes.get(`${projectIdentity}:${scope}`);
    const heldIds = new Set(deferred?.ids);
    for (const item of shadowQueue) {
        if (item.projectIdentity !== projectIdentity || item.scope !== scope) continue;
        for (const id of item.ids) heldIds.add(id);
    }
    return {
        heldIds,
        scanWillRetry: Boolean(
            pendingShadowBackfills.get(projectIdentity)?.has(scope) ||
                deferred?.scanNeeded ||
                deferred?.scanParked,
        ),
    };
}

export function _setChunkScopeRepairNowForTests(now: () => number): void {
    chunkScopeRepairNow = now;
}

export function _resetProjectEmbeddingRegistryForTests(): void {
    for (const registration of projectRegistrations.values()) {
        disposeProvider(registration.provider);
    }
    for (const registration of shadowRegistrations.values()) {
        disposeProvider(registration.provider);
    }
    projectRegistrations.clear();
    projectContextUsers.clear();
    shadowRegistrations.clear();
    preferDeferred = false;
    shadowQueue.length = 0;
    pendingShadowBackfills.clear();
    for (const deferred of deferredShadowScopes.values()) {
        if (deferred.timer !== undefined) clearTimeout(deferred.timer);
    }
    deferredShadowScopes.clear();
    shadowBackfillLastIds.clear();
    shadowBackfillStopReasons.clear();
    shadowBackfillLastWriteOutcomes.clear();
    dbForShadowQueue.clear();
    untrustedLoadProjects.clear();
    globalRegistrationGeneration = 0;
    projectSweepInProgress = false;
    testProviderFactory = null;
    shadowBackfillNow = () => Date.now();
    chunkScopeRepairNow = () => performance.now();
    setBootQuietPeriodForTests(null);
}

import { inRootAsyncContext } from "../../shared/sqlite";
