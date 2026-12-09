import { Buffer } from "node:buffer";
import { MEMORY_MURAL_BLOCK } from "../../agents/magic-context-prompt";
import {
    buildCompartmentBlock,
    CACHED_TRIM_PARTIAL_SQL,
    type Compartment,
    type CompartmentDateRanges,
    cachedHistoryCoversLatestCompartment,
    escapeXmlAttr,
    escapeXmlContent,
    getCompartments,
    getLastCompartmentEndMessageId,
    isPartialCompartmentEnd,
    type SessionFact,
} from "../../features/magic-context/compartment-storage";
import {
    loadAgentFragmentsAfter,
    loadDashboardFragmentsAfter,
    maxAgentFragmentId,
    renderStaleFragmentMarker,
} from "../../features/magic-context/memory/agent-fragments";
import {
    type AppliedProjection,
    type CommittedFragment,
    clearServedRecoveryTexts,
    hasAppliedSnapshot,
    readAppliedProjection,
    readFullyVisibleMemoryIds,
    readMemoryRevisions,
    readServedTextVisibleMemoryIds,
    recordServedRecoveryTexts,
    servedRecoveryTextsFor,
    writeHardProjection,
    writeSoftProjection,
} from "../../features/magic-context/memory/applied-projection";
import {
    CATEGORY_PRIORITY,
    V2_MEMORY_CATEGORIES,
} from "../../features/magic-context/memory/constants";
import { compareMemorySelectionPriority } from "../../features/magic-context/memory/memory-selection";
import {
    getMaxMemoryIdForProjects,
    getMemoriesByProject,
    getMemoriesByProjects,
} from "../../features/magic-context/memory/storage-memory";
import type { Memory } from "../../features/magic-context/memory/types";
import { resolveMuralWire } from "../../features/magic-context/mural/render-trigger";
import {
    type MuralPool,
    type MuralWireOptions,
    readMuralPool,
} from "../../features/magic-context/mural/resolve-mural";
import { isNoContentCompartment } from "../../features/magic-context/no-content-compartment";
import {
    describeRequestToolDefinitionChange,
    needsRequestToolIdentityAdoption,
} from "../../features/magic-context/request-tool-definitions";
import {
    GLOBAL_USER_PROFILE_PROJECT_PATH,
    getMaxM0MutationId,
    getMaxMemoryMutationId,
    getMaxMemoryMutationIdForProjects,
    getMemoryMutationsForRender,
    getMemoryMutationsForRenderByProjects,
    getProjectState,
    MEMORY_VISIBILITY_MUTATION_CATEGORY,
    persistCachedM0,
    queueAutoSearchHintDecisionRetirement,
    readProjectDocsCanonical,
} from "../../features/magic-context/storage";
import {
    sessionRenderCacheSelect,
    sessionRenderCacheValueSql,
    writeSessionRenderCache,
} from "../../features/magic-context/storage-session-cache";
import {
    readSessionMetaCollection,
    writeSessionMetaCollection,
} from "../../features/magic-context/storage-session-collections";
import {
    raiseForHeadWrite,
    readStoredHead,
} from "../../features/magic-context/storage-unserved-rewrite";
import {
    getActiveUserMemories,
    type UserMemory,
} from "../../features/magic-context/user-memory/storage-user-memory";
import {
    computeWorkspaceEpochFingerprint,
    expandWorkspaceIdentitySetWithAliases,
    resolveStoredPathWorkspaceIdentity,
    resolveWorkspaceIdentitySet,
    resolveWorkspaceShareCategories,
    sourceNameForMemory,
    type WorkspaceIdentitySet,
} from "../../features/magic-context/workspaces";
import { BoundedSessionMap } from "../../shared/bounded-session-map";
import { piModelRefToCanonical } from "../../shared/harness-provider-map";
import { sessionLog } from "../../shared/logger";
import {
    type Database,
    isSqliteTransactionOpen,
    type Statement as PreparedStatement,
} from "../../shared/sqlite";
import {
    logSlowWriteTransaction,
    WriteTransactionSteps,
} from "../../shared/write-transaction-timing";
import {
    MARKER_SUMMARY_TEXT,
    reconcileForkOrphanedCompactionMarkers,
} from "./compaction-marker-manager";
import {
    COMPARTMENT_RENDER_EPOCH,
    decodeCachedM0UpgradeIdentity,
    encodeCachedM0UpgradeIdentity,
    MEMORY_RENDER_FORMAT_EPOCH,
    readCachedM0MemoryIds,
    readCachedM0ToolDefinitionsHash,
    renderBudgetIdentityChanged,
    renderedBudgetShrinkReason,
    renderedBudgetSnapshot,
    withCachedM0MemoryIds,
    withCachedM0ToolDefinitionsHash,
} from "./compartment-render-epoch";
import { extractM0Block, renderCompartmentAtTier, renderDecayedCompartments } from "./decay-render";
import { historyLocalBudget } from "./decision-calibration";
import { isHostRenderedSystemMessage, markCoveredInstructionRow } from "./host-served-rows";
import { compareRawSessionMessageOrder, resolveHostServedBoundaryId } from "./read-session-chunk";
import { getMessageTimesFromOpenCodeDb } from "./read-session-db";
import { estimateTokens } from "./read-session-formatting";
import { projectCompartmentScores, readAppliedScoreWatermark } from "./score-projection";
import { refuseServedPrefix, replayServedPrefix, type ServedPrefix } from "./served-prefix";
import type { MessageLike } from "./tag-messages";
import { formatDate } from "./temporal-awareness";
import { renderUserProfileContent } from "./user-profile-render";

export interface PreparedCompartmentInjection {
    block: string;
    compartmentEndMessage: number;
    compartmentEndMessageId: string | null;
    compartmentEndMessagePartial?: boolean;
    compartmentCount: number;
    skippedVisibleMessages: number;
    factCount: number;
    memoryCount: number;
    rebuiltFromDb: boolean;
    /**
     * Set when the injection stayed degraded (boundary not in the visible
     * window) AND no durable compartment boundary is visible either, so no
     * safe re-anchor splice exists. The transform queues a fresh
     * materialization so the baseline is re-cut instead of silently looping
     * (#264 layer-B fallback).
     */
    needsFreshMaterialization?: boolean;
}

/**
 * In-memory cache of the last compartment injection result per session.
 * On non-flush passes, the cached result is replayed so that historian
 * publications between passes do not bust the Anthropic prompt-cache prefix.
 * The cache is invalidated explicitly via clearInjectionCache() after
 * historian/compressor/recomp write new compartments or facts.
 *
 * Bounded LRU: session.deleted clears entries explicitly, but sessions that
 * are never deleted (crashed OpenCode, force-quit, archived sessions) would
 * otherwise leak PreparedCompartmentInjection objects holding tens of KB of
 * XML each. 100 is generously above any realistic working set of active
 * sessions — evicted entries are simply recomputed on the next cache-busting
 * pass from the authoritative SQLite compartment state.
 */
const INJECTION_CACHE_MAX = 100;
type InjectionCacheEntry =
    | { db: Database; kind: "empty"; compartmentEndMessageId: string; renderedBytes: number }
    | { db: Database; kind: "populated"; injection: PreparedCompartmentInjection };

const injectionCache = new BoundedSessionMap<InjectionCacheEntry>(INJECTION_CACHE_MAX);

export function clearInjectionCache(sessionId: string): void {
    injectionCache.delete(sessionId);
    // A cache clear means compartment state changed (historian publish / recomp /
    // flush), so any in-flight degraded-mode bookkeeping for the OLD boundary is
    // stale. Reset it so the re-anchor countdown restarts against the new state.
    resetDegradedReanchorState(sessionId);
}

// ── Degraded-mode re-anchor (#263/#264) ─────────────────────────
//
// When the compartment boundary message is not in the visible window, the
// splice is a no-op and zero drops are queued. If a NEWER compaction marker
// (typically a fork-orphan, #263) cuts the window above our boundary, that
// state repeats on every pass with no recovery path (#264). Two layers fix
// it:
//   - Layer A (root cause): on the first degraded detection we run the
//     fork-orphan marker hygiene pass, which removes the foreign marker that
//     outranks ours so filterCompacted stops at our marker again.
//   - Layer B (resilience): if the boundary stays invisible for
//     REANCHOR_MIN_DEGRADED_PASSES consecutive rebuilds, we re-anchor the
//     splice to the newest durable compartment boundary that IS visible (or,
//     if none is visible, surface a fresh-materialization request) instead of
//     looping. The re-anchor changes bytes, so it only ever applies on a
//     cache-busting pass — never first-applied on a defer pass (invariant 2).

/**
 * Consecutive rebuilds during which the natural compartment boundary was not
 * present in the visible window. Reset to 0 the moment a rebuild finds the
 * boundary again. Defer-pass cache replays deliberately do NOT touch this —
 * they splice at the cached (possibly re-anchored) boundary and say nothing
 * about the natural boundary's visibility.
 */
const degradedRebuildCountBySession = new BoundedSessionMap<number>(INJECTION_CACHE_MAX);
/** Log-once latch so the re-anchor is announced loudly once, not per pass. */
const reAnchorLoggedBySession = new BoundedSessionMap<boolean>(INJECTION_CACHE_MAX);

/**
 * Number of consecutive degraded rebuilds before layer-B re-anchors. A small
 * threshold recovers fast; requiring more than one avoids reacting to a
 * single-pass transient (e.g. a marker-drain lag that heals next pass).
 */
const REANCHOR_MIN_DEGRADED_PASSES = 2;

export function resetDegradedReanchorState(sessionId: string): void {
    degradedRebuildCountBySession.delete(sessionId);
    reAnchorLoggedBySession.delete(sessionId);
}

function noteDegradedRebuild(sessionId: string): number {
    const next = (degradedRebuildCountBySession.get(sessionId) ?? 0) + 1;
    degradedRebuildCountBySession.set(sessionId, next);
    return next;
}

function clearDegradedRebuild(sessionId: string): void {
    degradedRebuildCountBySession.delete(sessionId);
    reAnchorLoggedBySession.delete(sessionId);
}

/** Announce a re-anchor loudly once per degraded episode, not per pass. */
function logReanchorOnce(sessionId: string, message: string, quiet: boolean): void {
    if (reAnchorLoggedBySession.get(sessionId)) return;
    reAnchorLoggedBySession.set(sessionId, true);
    if (!quiet) sessionLog(sessionId, message);
}

/**
 * Find the newest durable compartment whose end message IS present in the
 * visible window, scanning newest→oldest. Returns its index into
 * `compartments` or -1. This is the layer-B re-anchor target: splicing there
 * removes only messages covered by compartments that are actually in view, so
 * no history is lost even though a newer marker cut the window above us.
 */
function findVisibleReanchorIndex(
    compartments: readonly Compartment[],
    visibleMessageIds: ReadonlySet<string>,
): number {
    for (let index = compartments.length - 1; index >= 0; index -= 1) {
        const endMessageId = compartments[index]?.endMessageId;
        if (
            typeof endMessageId === "string" &&
            endMessageId.length > 0 &&
            visibleMessageIds.has(endMessageId)
        ) {
            return index;
        }
    }
    return -1;
}

/**
 * Return the set of project-memory ids whose CURRENT text is shown in full in
 * the m[0]+m[1] prompt pair this session is serving. Used by ctx_search to
 * hard-filter memories the agent already sees in context. A memory whose text
 * changed since it was served is not visible, so search returns its current
 * text; cues and stale-memory markers never hide a memory.
 *
 * Returns null when nothing is known to be visible (callers then don't filter —
 * the worst case is a redundant memory result, not a correctness issue).
 */
export function getVisibleMemoryIds(db: Database, sessionId: string): Set<number> | null {
    try {
        // A fresh recovery pair served by this process is described by neither
        // session_meta nor the projection; judge visibility by what it showed.
        const recovery = servedRecoveryTextsFor(sessionId);
        if (recovery) {
            const visible = readServedTextVisibleMemoryIds(db, recovery);
            return visible.size > 0 ? visible : null;
        }
        const projected = readFullyVisibleMemoryIds(db, sessionId);
        if (projected !== undefined) return projected.size > 0 ? projected : null;
        const row = db
            .transaction(() => {
                const header = db
                    .prepare(
                        `SELECT ${sessionRenderCacheSelect("cached_m0_bytes")},
                    ${sessionRenderCacheSelect("cached_m1_bytes")}
                FROM session_meta WHERE session_id = ?`,
                    )
                    .get(sessionId) as
                    | {
                          cached_m0_bytes: Buffer | Uint8Array | null;
                          cached_m1_bytes: Buffer | Uint8Array | null;
                      }
                    | undefined;
                return header
                    ? {
                          ...header,
                          memory_block_ids: readSessionMetaCollection(
                              db,
                              sessionId,
                              "memory_block_ids",
                          ) as string | null,
                      }
                    : null;
            })
            .deferred();
        if (!row?.memory_block_ids) return null;
        const parsed = JSON.parse(row.memory_block_ids) as unknown;
        if (!Array.isArray(parsed)) return null;
        const ids = new Set<number>();
        for (const value of parsed) {
            if (typeof value === "number" && Number.isFinite(value)) ids.add(value);
        }
        if (ids.size === 0) return null;
        // No applied tuple (a cache from before projections, or a legacy tuple):
        // keep only ids whose current text is still what the cached pair shows.
        // Without cached bytes the id list is all there is.
        if (!row.cached_m0_bytes) return ids;
        const texts = [row.cached_m0_bytes, row.cached_m1_bytes].flatMap((bytes) =>
            bytes ? [decodeM0Bytes(bytes) ?? ""] : [],
        );
        const visible = readServedTextVisibleMemoryIds(db, texts, ids);
        return visible.size > 0 ? visible : null;
    } catch {
        return null;
    }
}

export interface CompartmentInjectionResult {
    injected: boolean;
    prependedMessageCount: number;
    compartmentEndMessage: number;
    compartmentCount: number;
    skippedVisibleMessages: number;
}

export function renderMemoryBlock(memories: Memory[]): string | null {
    return renderMemoryBlockV2(memories) || null;
}

/**
 * Return the memories `renderHistorianMemoryBlock` renders, in the order it
 * renders them (by category priority, then input order). Rendering any prefix
 * of this list reproduces the first lines of the full block, so a caller that
 * must shrink the block to fit a model window can drop the lowest-priority
 * lines by taking a shorter prefix.
 */
export function orderHistorianMemories(memories: Memory[]): Memory[] {
    const ordered: Memory[] = [];
    for (const category of CATEGORY_PRIORITY) {
        for (const memory of memories) {
            if (memory.category === category) ordered.push(memory);
        }
    }
    return ordered;
}

/**
 * The historian's `<project-memory>` block. Canonical form: category-grouped
 * `- <fact>` lines WITHOUT memory ids, ordered by CATEGORY_PRIORITY (v2
 * taxonomy first, then the legacy categories so pre-v2 rows remain visible);
 * categories outside the priority list are not rendered.
 *
 * Why this differs from the agent-facing wire (`renderMemoryBlockV2`, which
 * emits `#id: fact`): the historian system prompt uses this block only for
 * content-based fact dedup ("scan <project_memory> and silently skip any fact
 * that overlaps") and contradiction reporting — it never addresses a memory by
 * id. Ids exist on the m0/m1 wire so the `<memory-updates>` corrections block
 * can point at baseline lines (`<updated id="N">`, `<removed id="N">`); the
 * historian has no such corrections mechanism, so ids would be noise. Both
 * lanes must emit this exact form: the Rust port
 * (crates/mc-module/src/historian_prompt.rs `render_historian_memory_block`)
 * renders the same bytes, and the historian prompt golden
 * (crates/mc-module/testdata/historian-prompt-golden.json) pins byte parity.
 */
export function renderHistorianMemoryBlock(memories: Memory[]): string | null {
    const byCategory = new Map<string, Memory[]>();
    for (const m of memories) {
        const existing = byCategory.get(m.category);
        if (existing) {
            existing.push(m);
        } else {
            byCategory.set(m.category, [m]);
        }
    }

    const sections: string[] = [];
    for (const category of CATEGORY_PRIORITY) {
        const categoryMemories = byCategory.get(category);
        if (!categoryMemories || categoryMemories.length === 0) {
            continue;
        }
        sections.push(
            `<${category}>`,
            ...categoryMemories.map((m) => `- ${escapeXmlContent(m.content)}`),
            `</${category}>`,
        );
    }

    if (sections.length === 0) {
        return null;
    }

    return `<project-memory>\n${sections.join("\n")}\n</project-memory>`;
}

/** Constraint keywords that signal a memory encodes a rule rather than a description. */
const CONSTRAINT_KEYWORDS = /\b(must|never|always|cannot|should not|must not)\b/i;

/**
 * Assign a utility tier to a memory for injection priority.
 * Lower tier = higher priority (packed first).
 *
 * Tier 0: Agent actually searched for and found this memory.
 * Tier 1: Contains constraint/rule keywords — likely guards against a real bug.
 * Tier 2: Everything else.
 */
function utilityTier(m: Memory): number {
    if (m.retrievalCount > 0) return 0;
    if (CONSTRAINT_KEYWORDS.test(m.content)) return 1;
    return 2;
}

/**
 * Sort memories by priority and trim to budget.
 *
 * Priority order:
 *   1. permanent status first
 *   2. utility tier (retrieved > constraint > other)
 *   3. seen count descending
 *   4. shorter content first (fit more memories in budget)
 *   5. deterministic id tiebreaker for cache stability
 *
 * Uses the real Claude tokenizer (via estimateTokens) so the trim stays
 * consistent with the rest of the plugin's token math — mismatching units
 * (chars/4 here vs real tokens elsewhere) caused either under- or
 * over-injection of memories, depending on memory content shape.
 */
export function trimMemoriesToBudget(
    sessionId: string,
    memories: Memory[],
    budgetTokens: number,
): Memory[] {
    const sorted = [...memories].sort((a, b) => {
        // Permanent memories first
        if (a.status === "permanent" && b.status !== "permanent") return -1;
        if (b.status === "permanent" && a.status !== "permanent") return 1;
        // Then by utility tier (lower = higher priority)
        const tierDiff = utilityTier(a) - utilityTier(b);
        if (tierDiff !== 0) return tierDiff;
        // Then by seen count descending (more frequently seen = higher priority)
        const seenDiff = b.seenCount - a.seenCount;
        if (seenDiff !== 0) return seenDiff;
        // Prefer shorter memories so more fit in budget
        const lenDiff = a.content.length - b.content.length;
        if (lenDiff !== 0) return lenDiff;
        // Deterministic tiebreaker by id to ensure stable ordering for cache safety
        return a.id - b.id;
    });

    const result: Memory[] = [];

    for (const memory of sorted) {
        // Render the candidate block so legacy callers measure the same grouped
        // bytes they inject, including a category's tags only when it survives.
        const candidate = [...result, memory];
        if (estimateTokens(renderMemoryBlockV2(candidate)) > budgetTokens) {
            break;
        }
        result.push(memory);
    }

    if (result.length < memories.length) {
        sessionLog(
            sessionId,
            `trimmed memories from ${memories.length} to ${result.length} to fit injection budget of ${budgetTokens} tokens`,
        );
    }

    return result;
}

/**
 * Return only rows between OpenCode's marker boundary and the in-memory trim
 * boundary. filterCompacted requires a user marker row, so an assistant-ended
 * compartment can temporarily re-expose the assistant suffix after that user.
 */
export function selectHiddenMessagesAtCompactionSeam(
    messagesBeforeTrim: MessageLike[],
    skippedVisibleMessages: number,
): MessageLike[] {
    const trimmed = messagesBeforeTrim.slice(0, skippedVisibleMessages);
    let markerBoundaryIndex = -1;
    for (let index = trimmed.length - 1; index >= 0; index -= 1) {
        if (trimmed[index]?.info.role === "user") {
            markerBoundaryIndex = index;
            break;
        }
    }
    return markerBoundaryIndex < 0 ? [] : trimmed.slice(markerBoundaryIndex + 1);
}

/**
 * Remove the first `count` messages, setting aside the id-less instruction rows
 * among them (OpenCode 2 instruction updates). The caller decides later in the
 * pass whether those are served; see storage-host-instruction-retention.ts.
 */
function cutCoveredPrefix(
    messages: MessageLike[],
    count: number,
    coveredInstructions: MessageLike[],
): void {
    const removed = messages.splice(0, count);
    for (const message of removed) {
        if (!isHostRenderedSystemMessage(message)) continue;
        // Marked like a restored covered row, so a request that serves it again
        // can still be saved as the last-known-good copy (see lkg-replay.ts).
        markCoveredInstructionRow(message.info);
        coveredInstructions.push(message);
    }
}

/** Per-pass diagnostic only; not part of the rendered injection or its cache. */
export interface RestoredBoundaryDiagnostic {
    restoredAfterId: string;
    expectedAbsence: boolean;
}

export function prepareCompartmentInjection(
    db: Database,
    sessionId: string,
    messages: MessageLike[],
    isCacheBusting: boolean,
    /**
     * Receives the covered id-less instruction rows this trim removes. Every
     * caller in a pass must pass that pass's one list, or a row cut here is
     * neither served nor set aside (see storage-host-instruction-retention.ts).
     */
    coveredInstructions: MessageLike[],
    projectPath?: string,
    injectionBudgetTokens?: number,
    temporalAwareness?: boolean,
    frozenBaseline?: CachedBaselineBoundary,
    restoredBoundaryDiagnostic?: RestoredBoundaryDiagnostic,
): PreparedCompartmentInjection | null {
    if (restoredBoundaryDiagnostic) restoredBoundaryDiagnostic.expectedAbsence = false;
    // On defer (cache-safe) passes, replay the cached injection result so that
    // historian publications between passes do not bust the prompt-cache prefix.
    const cached = injectionCache.get(sessionId);
    if (cached && cached.db !== db) {
        // Session ids are unique in production, but tests and explicit database
        // paths can reuse one across independent stores. Never replay a block
        // rendered from a different database into the current session.
        //
        // clearInjectionCache (not a bare delete) so the degraded-mode re-anchor
        // bookkeeping is dropped with it: that count gates a byte-CHANGING
        // re-anchor, so inheriting another store's episode could re-anchor early
        // — the same cross-store leak, on the path where it costs more.
        clearInjectionCache(sessionId);
    }
    const usableCached = cached?.db === db ? cached : undefined;

    if (
        !isCacheBusting &&
        usableCached &&
        (!frozenBaseline?.hasCachedM0 ||
            (usableCached.kind === "empty"
                ? frozenBaseline.boundary === null
                : usableCached.injection.compartmentEndMessageId ===
                  (frozenBaseline.boundary ?? "")))
    ) {
        if (usableCached.kind === "empty") {
            return null;
        }
        const prepared = usableCached.injection;
        if (prepared.compartmentEndMessageId === null) {
            sessionLog(
                sessionId,
                "compartment injection cache in degraded mode (null boundary), forcing rebuild",
            );
        } else {
            // Re-do the splice with the cached boundary (messages are rebuilt fresh each pass)
            if (prepared.compartmentEndMessageId.length > 0) {
                const cutoffIndex = findBoundaryIndex(
                    sessionId,
                    messages,
                    prepared.compartmentEndMessageId,
                );
                if (cutoffIndex >= 0) {
                    cutCoveredPrefix(
                        messages,
                        cutoffIndex +
                            ((
                                frozenBaseline?.hasCachedM0
                                    ? frozenBaseline.partial
                                    : prepared.compartmentEndMessagePartial
                            )
                                ? 0
                                : 1),
                        coveredInstructions,
                    );
                } else {
                    // Boundary message not in array — covered messages were already
                    // trimmed by OpenCode (compaction, old history not sent). The splice
                    // is effectively a no-op because there's nothing to splice out.
                    // Keep the cached injection so <session-history> stays stable on
                    // defer passes instead of alternating between injected/not-injected.
                    sessionLog(
                        sessionId,
                        `compartment injection: cached boundary ${prepared.compartmentEndMessageId} not in messages (already trimmed), reusing cache`,
                    );
                }
            }
            return { ...prepared, rebuiltFromDb: false };
        }
    }

    // A compartment whose endpoints could not be re-derived after the host
    // changed store projections still renders: its summary IS the history and
    // does not depend on the raw rows (most old compartments outlive their raw
    // rows anyway once the host prunes them). Only its start/end coordinates
    // are stale, and range recovery refuses those by rebase_status, so the
    // agent gets the compartment text and a clear refusal instead of a gap.
    const compartments = getCompartments(db, sessionId);
    // v2 faithful facts: session_facts is retired as a render source. Facts are
    // promoted to project memory and render via <project-memory>. We no longer
    // read or render session_facts here (matching the runner's removed write
    // side); legacy pre-v2 rows are left un-rendered.
    const facts: SessionFact[] = [];

    let memoryBlock: string | undefined;
    let memoryCount = 0;
    if (projectPath) {
        // Use cached memory block to avoid cache busting on background changes (ctx_memory write, promotion).
        // Cache is cleared by replaceSessionFacts/replaceAllCompartmentState after historian/compressor/recomp.
        // Read the stable payload and its count in the same SQLite snapshot.
        const cachedMemory = db
            .prepare(
                `SELECT ${sessionRenderCacheSelect("memory_block_cache")}, memory_block_count FROM session_meta WHERE session_id = ?`,
            )
            .get(sessionId) as { memory_block_cache: string; memory_block_count: number } | null;

        if (cachedMemory?.memory_block_cache) {
            memoryBlock = cachedMemory.memory_block_cache;
            memoryCount = cachedMemory.memory_block_count;
        } else {
            let memories = getMemoriesByProject(db, projectPath, ["active", "permanent"]);
            if (injectionBudgetTokens && memories.length > 0) {
                memories = trimMemoriesToBudget(sessionId, memories, injectionBudgetTokens);
            }
            memoryCount = memories.length;
            memoryBlock = renderMemoryBlock(memories) ?? undefined;
            // Capture ids of memories actually rendered in the block. Stored in
            // session_meta.memory_block_ids as JSON so ctx_search can hard-filter
            // them out of search results (the agent already sees them in <session-history>).
            const renderedIds = memories.map((m) => m.id);

            // Snapshot so subsequent turns reuse the same block without cache bust.
            // Swallow SQLITE_BUSY: the cache is a pure optimization (the block itself
            // is already computed and returned below). If another writer holds the DB
            // past busy_timeout=5s — typically a concurrent dreamer/historian child
            // session or a second OpenCode process — we'd rather let the transform
            // proceed with a one-turn cache miss than crash the user's prompt.
            // Issue: https://github.com/cortexkit/magic-context/issues/23
            try {
                db.transaction(() => {
                    writeSessionRenderCache(db, sessionId, "memory_block_cache", memoryBlock ?? "");
                    writeSessionMetaCollection(
                        db,
                        sessionId,
                        "memory_block_ids",
                        JSON.stringify(renderedIds),
                    );
                    db.prepare(
                        "UPDATE session_meta SET memory_block_count = ? WHERE session_id = ?",
                    ).run(memoryCount, sessionId);
                }).immediate();
            } catch (error) {
                const code = (error as { code?: string } | null)?.code;
                if (code === "SQLITE_BUSY") {
                    sessionLog(
                        sessionId,
                        "memory_block_cache UPDATE hit SQLITE_BUSY, skipping snapshot for this turn",
                    );
                } else {
                    throw error;
                }
            }
        }
    }

    // Nothing to inject if we have no compartments, no facts, and no memories
    if (compartments.length === 0 && facts.length === 0 && !memoryBlock) {
        injectionCache.set(sessionId, {
            db,
            kind: "empty",
            compartmentEndMessageId: "",
            renderedBytes: 0,
        });
        return null;
    }

    let dateRanges: CompartmentDateRanges | undefined;
    if (temporalAwareness && compartments.length > 0) {
        // Resolve start/end message times from OpenCode's DB in a single batched query.
        const ids = new Set<string>();
        for (const c of compartments) {
            if (c.startMessageId) ids.add(c.startMessageId);
            if (c.endMessageId) ids.add(c.endMessageId);
        }
        const times = getMessageTimesFromOpenCodeDb(sessionId, Array.from(ids));
        const byId = new Map<number, { start: string; end: string }>();
        for (const c of compartments) {
            const startMs = times.get(c.startMessageId);
            const endMs = times.get(c.endMessageId);
            if (startMs !== undefined && endMs !== undefined) {
                byId.set(c.id, { start: formatDate(startMs), end: formatDate(endMs) });
            }
        }
        if (byId.size > 0) dateRanges = { byId };
    }

    const block = buildCompartmentBlock(compartments, facts, memoryBlock, dateRanges);

    // When there are no compartments yet (new session, or memories seeded before
    // historian first run), inject memories/facts without a boundary cutoff.
    // No messages are spliced because there's nothing to replace — the block is
    // prepended to message[0] the same way system-level context is.
    if (compartments.length === 0) {
        const result: PreparedCompartmentInjection = {
            block,
            compartmentEndMessage: 0,
            compartmentEndMessageId: "",
            compartmentCount: 0,
            skippedVisibleMessages: 0,
            factCount: facts.length,
            memoryCount,
            rebuiltFromDb: true,
        };
        injectionCache.set(sessionId, { db, kind: "populated", injection: result });
        return result;
    }

    const lastCompartment = compartments[compartments.length - 1];
    const lastEnd = lastCompartment.endMessage;
    // A newest compartment without an end id cannot be placed; trim at the
    // newest one that can (see lastCompartmentBoundaryId).
    const lastEndMessageId = newestCompartmentEndId(compartments) ?? "";

    // Modern m0/m1 preparation keeps the persisted baseline boundary. Only final
    // delivery may advance it after prefix preflight, so contention cannot remove
    // raw history that the replayed summary does not cover. Legacy sessions with
    // no m0 baseline retain their existing latest-compartment trim behavior.
    let trimEndMessageId = lastEndMessageId;
    const baseline = frozenBaseline ?? readCachedBaselineState(db, sessionId);
    let trimEndMessagePartial = compartments.some(
        (row) => row.endMessageId === lastEndMessageId && row.endBlockIndex != null,
    );
    if (!isCacheBusting || baseline.hasCachedM0) {
        // A modern prefix is only a candidate for refresh here. Keep its raw
        // boundary frozen until the off-wire renderer has actually chosen bytes.
        if (baseline.hasCachedM0) {
            // v2 cold defer rebuild (in-memory cache lost post-restart). Trim ONLY
            // to what the replayed cached m[1] actually covers.
            if (baseline.boundary) {
                trimEndMessageId = baseline.boundary;
                trimEndMessagePartial = baseline.partial;
            } else {
                // hasCachedM0 but null boundary: m[0]/m[1] was materialized BEFORE
                // any compartment boundary existed (the common new-session case — a
                // fresh session materializes m[0] with 0 compartments, then the
                // first historian publish lands, then a restart before the next
                // exec pass). The cached m[1] summarizes NONE of the current
                // compartments, so trimming to the latest boundary would drop a
                // compartment's raw messages that live in neither m[0] nor m[1] →
                // silent history loss. Suppress the trim entirely: keep all raw
                // messages in the tail; the next exec pass folds them into m[1].
                trimEndMessageId = "";
            }
        }
        // else: legacy / never-materialized v1 session (no cached m[0]) → keep the
        // latest-compartment boundary (the original v1 trim behavior).
    }

    if (trimEndMessageId.length === 0) {
        sessionLog(
            sessionId,
            "injecting legacy compartments without visible-prefix trimming because latest stored compartment has no end_message_id",
            {
                compartmentCount: compartments.length,
                compartmentEndMessage: lastEnd,
            },
        );
        const result: PreparedCompartmentInjection = {
            block,
            compartmentEndMessage: lastEnd,
            compartmentEndMessageId: "",
            compartmentCount: compartments.length,
            skippedVisibleMessages: 0,
            factCount: facts.length,
            memoryCount,
            rebuiltFromDb: true,
        };
        injectionCache.set(sessionId, { db, kind: "populated", injection: result });
        return result;
    }

    let skippedVisibleMessages = 0;
    let needsFreshMaterialization = false;
    let resultEndMessage: number = lastEnd;
    let resultEndMessageId: string | null = null;
    let resultEndMessagePartial = false;
    const cutoffIndex = findBoundaryIndex(sessionId, messages, trimEndMessageId);
    if (cutoffIndex >= 0) {
        // Natural boundary is visible — normal splice, and any degraded-mode
        // bookkeeping from earlier passes is cleared.
        clearDegradedRebuild(sessionId);
        skippedVisibleMessages = cutoffIndex + (trimEndMessagePartial ? 0 : 1);
        cutCoveredPrefix(messages, skippedVisibleMessages, coveredInstructions);
        resultEndMessageId = trimEndMessageId;
        resultEndMessagePartial = trimEndMessagePartial;
    } else {
        // The adapter can prove that this boundary was deliberately left out of
        // the restored window. Keep the existing missing-boundary decisions;
        // only the diagnostics distinguish that case from an unexpected gap.
        const quiet = restoredBoundaryDiagnostic?.restoredAfterId === trimEndMessageId;
        if (restoredBoundaryDiagnostic) restoredBoundaryDiagnostic.expectedAbsence = quiet;
        const degradedCount = noteDegradedRebuild(sessionId);
        // Remove fork-orphan markers only on a pass already rebuilding.
        // A cold defer must neither change host rows nor consume the opportunity
        // for a later rebuilding pass to repair the degraded window.
        if (isCacheBusting) {
            reconcileForkOrphanedCompactionMarkers(db, sessionId, isCacheBusting);
        }

        let reAnchored = false;
        if (degradedCount >= REANCHOR_MIN_DEGRADED_PASSES && isCacheBusting) {
            // Layer B (#264): the boundary has stayed invisible for long enough;
            // stop looping and re-anchor. This changes bytes, so it only runs on a
            // cache-busting pass (never first-applied on a defer pass).
            const visibleMessageIds = new Set<string>();
            for (const message of messages) {
                if (typeof message.info.id === "string") visibleMessageIds.add(message.info.id);
            }
            const reAnchorIndex = findVisibleReanchorIndex(compartments, visibleMessageIds);
            if (reAnchorIndex >= 0) {
                const reAnchorCompartment = compartments[reAnchorIndex];
                const reAnchorCutoff = findBoundaryIndex(
                    sessionId,
                    messages,
                    reAnchorCompartment.endMessageId,
                );
                if (reAnchorCutoff >= 0) {
                    resultEndMessagePartial = compartments.some(
                        (row) =>
                            row.endMessageId === reAnchorCompartment.endMessageId &&
                            row.endBlockIndex != null,
                    );
                    skippedVisibleMessages = reAnchorCutoff + (resultEndMessagePartial ? 0 : 1);
                    cutCoveredPrefix(messages, skippedVisibleMessages, coveredInstructions);
                    resultEndMessage = reAnchorCompartment.endMessage;
                    resultEndMessageId = reAnchorCompartment.endMessageId;
                    reAnchored = true;
                    logReanchorOnce(
                        sessionId,
                        `compartment injection re-anchored: natural boundary ${trimEndMessageId} not visible for ${degradedCount} passes; splicing at visible compartment boundary ${resultEndMessageId} (ordinal ${resultEndMessage})`,
                        quiet,
                    );
                }
            }
            if (!reAnchored) {
                // No durable compartment boundary is visible either, so there is no
                // safe splice target. Surface the state and request a fresh
                // materialization to re-cut the baseline instead of silently looping.
                needsFreshMaterialization = true;
                logReanchorOnce(
                    sessionId,
                    `compartment injection degraded: boundary ${trimEndMessageId} not visible for ${degradedCount} passes and no compartment boundary is visible; requesting fresh materialization to re-cut the baseline`,
                    quiet,
                );
            }
        } else if (!quiet) {
            sessionLog(
                sessionId,
                `compartment injection entering degraded mode: boundary ${trimEndMessageId} not in visible messages (consecutive degraded passes: ${degradedCount})`,
            );
        }
    }

    const result: PreparedCompartmentInjection = {
        block,
        compartmentEndMessage: resultEndMessage,
        compartmentEndMessageId: resultEndMessageId,
        compartmentEndMessagePartial: resultEndMessagePartial,
        compartmentCount: compartments.length,
        skippedVisibleMessages,
        factCount: facts.length,
        memoryCount,
        rebuiltFromDb: true,
    };
    if (needsFreshMaterialization) {
        result.needsFreshMaterialization = true;
    }
    injectionCache.set(sessionId, { db, kind: "populated", injection: result });
    return result;
}

/**
 * Read the persisted m[0]/m[1] baseline state for the cold-rebuild trim decision:
 *   - `hasCachedM0`: a v2 cached m[0] snapshot exists. Distinguishes a
 *     materialized-but-boundaryless session (null boundary is meaningful → the
 *     summary covers NO compartment, so do not trim) from a legacy /
 *     never-materialized v1 session (no cache → fall back to latest boundary).
 *   - `boundary`: the latest compartment end message id the cached m[1] covers,
 *     or null when m[0] was materialized before any compartment boundary existed.
 *
 * `hasCachedM0` is the discriminator, NOT boundary-nullness: null boundary with a
 * present cache is a legitimate state (a fresh session materializes m[0] with 0
 * compartments), and treating it as "fall back to latest" reintroduced the very
 * history-loss the cold-rebuild trim exists to prevent.
 */
interface CachedBaselineBoundary {
    hasCachedM0: boolean;
    boundary: string | null;
    partial: boolean;
}

function readCachedBaselineState(db: Database, sessionId: string): CachedBaselineBoundary {
    const row = db
        .prepare(
            `SELECT ${sessionRenderCacheSelect("cached_m0_bytes", "m0")}, cached_m0_last_baseline_end_message_id AS boundary,
                ${CACHED_TRIM_PARTIAL_SQL} AS partial FROM session_meta WHERE session_id = ?`,
        )
        .get(sessionId) as { m0: unknown; boundary: string | null; partial: number } | undefined;
    const boundary = row?.boundary;
    return {
        hasCachedM0: row?.m0 != null,
        boundary: boundary && boundary.length > 0 ? boundary : null,
        partial: row?.partial === 1,
    };
}

export function renderCompartmentInjection(
    sessionId: string,
    messages: MessageLike[],
    prepared: PreparedCompartmentInjection,
): CompartmentInjectionResult {
    const historyBlock = `<session-history>\n${prepared.block}\n</session-history>`;
    const firstMessage = messages[0];
    const textPart = firstMessage ? findFirstTextPart(firstMessage.parts) : null;
    let prependedMessageCount = 0;
    if (!firstMessage || !textPart || isDroppedPlaceholder(textPart.text)) {
        prependedMessageCount = 1;
        // synthetic: true — injected context, not a real user turn. Keeps it out
        // of OpenCode's auto-title gate (issue #129) while still reaching the
        // model (toModelMessagesEffect filters `ignored`, not `synthetic`).
        messages.unshift({
            info: { role: "user", sessionID: sessionId },
            parts: [{ type: "text", text: historyBlock, synthetic: true }],
        });
    } else {
        textPart.text = `${historyBlock}\n\n${textPart.text}`;
    }

    const memoryLabel = prepared.memoryCount > 0 ? ` + ${prepared.memoryCount} memories` : "";
    if (prepared.compartmentCount > 0) {
        sessionLog(
            sessionId,
            `injected ${prepared.compartmentCount} compartments + ${prepared.factCount} facts${memoryLabel} into message[0]`,
        );
    } else {
        sessionLog(
            sessionId,
            `injected ${prepared.factCount} facts${memoryLabel} into message[0] (no compartments yet)`,
        );
    }

    return {
        injected: true,
        prependedMessageCount,
        compartmentEndMessage: prepared.compartmentEndMessage,
        compartmentCount: prepared.compartmentCount,
        skippedVisibleMessages: prepared.skippedVisibleMessages,
    };
}

function findFirstTextPart(parts: unknown[]): { type: string; text: string } | null {
    for (const part of parts) {
        if (part === null || typeof part !== "object") continue;
        const p = part as Record<string, unknown>;
        if (p.type === "text" && typeof p.text === "string" && !p.ignored) {
            return p as unknown as { type: string; text: string };
        }
    }
    return null;
}

function isDroppedPlaceholder(text: string): boolean {
    return /^\[dropped §\d+§\]$/.test(text.trim());
}

export interface M0SnapshotMarkers {
    /**
     * Highest staged `/ctx-rescore` selection rendered into these bytes. Selections
     * staged later wait for the next natural rebuild of this head; a difference here
     * never triggers one on its own.
     */
    scoreSelectionWatermark?: number;
    projectMemoryEpoch: number;
    workspaceFingerprint: string | null;
    projectUserProfileVersion: number;
    maxCompartmentSeq: number;
    maxMemoryId: number;
    maxMutationId: number;
    maxMemoryMutationId: number;
    projectDocsHash: string;
    materializedAt: number;
    sessionFactsVersion: number;
    upgradeState: string | null;
    compartmentRenderEpoch: string | null;
    /** Records the renderer used by cached bytes; written on a natural HARD but never triggers one. */
    memoryRenderEpoch: string | null;
    // HARD-bust markers are captured from runtime signals at the injectM0M1
    // call site (NOT a pure DB read), so readCurrentM0SnapshotMarkers takes
    // them as inputs. The names-only tool-set hash is attribution; the optional
    // name/description identity comes only from OpenCode 2's context hook.
    systemHash: string;
    toolSetHash: string;
    toolDefinitionsHash?: string | null;
    modelKey: string;
    projectIdentity?: string | null;
    /** Hash of the image identity folded into this m0 baseline. */
    muralHash?: string | null;
    muralEnabled: boolean | null;
    renderBudgetIdentity: string | null;
    /** Numeric allowances used by the cached render; absent on older baselines. */
    renderedBudgets?: string | null;
}

/**
 * Runtime cache-eviction signals threaded into the materialization decision.
 * These are NOT derived from durable DB state like the content markers — they
 * come from the current flight (system-prompt hash, tool-set fingerprint,
 * provider/model key). Only the session context's
 * name/description identity can trigger a tool change; the names-only hash is attribution.
 */
export interface M0HardSignals {
    systemHash: string;
    /** Empty or absent means the provider tool set is not observable this pass. */
    toolSetHash?: string;
    /** OpenCode 2 only: sorted names/descriptions observed by this session's context hook. */
    toolDefinitionsHash?: string;
    modelKey: string;
    /**
     * True when the provider cache TTL has elapsed since lastResponseTime.
     * Recorded for logs only: an expired cache never triggers a fold, because
     * resending the same bytes keeps signed thinking valid and costs the same
     * re-read as a rebuild.
     */
    cacheExpired: boolean;
    /** Epoch ms of the last completed assistant response (end-of-turn). */
    lastResponseTime: number;
    /**
     * A native host compaction heading the live window, read from the messages
     * the host served this pass before anything trimmed them. Absent when the
     * window does not start with one.
     */
    hostCompaction?: HostCompactionWindow;
}

/**
 * A native OpenCode compaction (`/compact` or automatic) heading the live window.
 * OpenCode then serves [compaction request, summary, retained tail, newer rows]
 * and stops loading everything older. Magic Context's own marker pair has the
 * same shape and is never reported here.
 */
export interface HostCompactionWindow {
    compactionMessageId: string;
    summaryMessageId: string;
    /** Epoch ms at which the host finished writing the summary. */
    completedAt: number;
}

const EMPTY_HARD_SIGNALS: M0HardSignals = {
    systemHash: "",
    toolSetHash: "",
    modelKey: "",
    cacheExpired: false,
    lastResponseTime: 0,
};

export interface M0M1State {
    memoryBlockCount?: number | null;
    cachedM0ScoreSelectionWatermark?: number;
    sessionId: string;
    isSubagent?: boolean;
    cachedM0Bytes: Buffer | null;
    cachedM1Bytes: Buffer | null;
    cachedM0TrimBoundaryId?: string | null;
    cachedM0TrimBoundaryPartial?: boolean;
    cachedM0ProjectMemoryEpoch: number | null;
    cachedM0WorkspaceFingerprint: string | null;
    cachedM0ProjectUserProfileVersion: number | null;
    cachedM0MaxCompartmentSeq: number | null;
    cachedM0MaxMemoryId: number | null;
    cachedM0MaxMutationId: number | null;
    cachedM0MaxMemoryMutationId: number | null;
    cachedM0ProjectDocsHash: string | null;
    cachedM0MaterializedAt: number | null;
    cachedM0SessionFactsVersion: number | null;
    cachedM0UpgradeState: string | null;
    cachedM0SystemHash: string | null;
    cachedM0ToolSetHash: string | null;
    cachedM0ModelKey: string | null;
    cachedM0ProjectIdentity?: string | null;
    snapshotMarkers?: M0SnapshotMarkers | null;
    /** Keep the persisted mural image unchanged for the current cached M0 prompt;
     * replace it only when the next normal hard cache fold rebuilds that prompt. */
    cachedM0MuralDataUrl?: string | null;
    cachedM0MuralHash?: string | null;
}

export interface M0M1RenderOptions {
    /** Called inside the cache write transaction, only when the served M1 or cut changes. */
    onM1Commit?: () => void;
    db: Database;
    sessionId: string;
    messages?: MessageLike[];
    state: M0M1State;
    projectPath?: string;
    projectDirectory?: string;
    /** Defaults true. When false, m[0] omits the <project-docs> block and stores an empty docs hash. */
    injectDocs?: boolean;
    /** Defaults true. When false, suppress every memory-derived m[0]/m[1] surface. */
    memoryEnabled?: boolean;
    memoryInjectionBudgetTokens?: number;
    historyBudgetTokens?: number;
    historyBudgetPolicyIdentity?: string;
    userProfileBudgetTokens?: number;
    temporalAwareness?: boolean;
    /** Experimental image injection. The caller resolves model capability from
     * the models.dev metadata; unknown capability means no image is injected.
     * Normally left undefined: the mural is now rendered ON DEMAND inside the
     * HARD fold from `muralEnabled` + the fold's model key (see resolveMuralWire),
     * so the injected data-url only swaps on a natural fold. Tests may still pass
     * an explicit `mural` to drive the render deterministically. */
    mural?: { enabled: boolean; supportsVision: boolean; dataUrl?: string; contentHash?: string };
    /** Mural feature switch (mural.enabled). When true
     * and the fold's model accepts images, materializeM0 resolves + renders the
     * deterministic mural on demand and folds its image into the m[0] baseline. */
    muralEnabled?: boolean;
    isCacheBustingPass?: boolean;
    /** Like a flush, wrapup does not request a rewrite of the cached baseline.
     * Merge an oversized summary delta into the baseline on the next rebuild
     * instead of doing it on the pass that first serves the wrapup summaries. */
    skipPressureRefold?: boolean;
    /** Force/emergency may serve a fresh recovery prefix even if persistence loses contention. */
    allowFreshContentionFallback?: boolean;
    /** Exact off-wire prefix chosen before reduction gates; do not decide again at delivery. */
    preparedPrefix?: InjectM0M1Result;
    /** Preserve the original host message order so prefix trimming can still identify the boundary after replay or pruning removes rows. */
    prefixTrimSourceOrder?: PrefixTrimSourceOrder;
    /** Persisted pair captured before a fallible preflight. Contention may recover
     * from it, but must not adopt a newer row written while the preflight ran. */
    contentionFallbackPrefix?: InjectM0M1Result;
    /**
     * Compaction-off mode (issue #266): materialize through the
     * zero-compartment path — memory/docs/user-profile render into m[0], but
     * historical compartment rows never reach `<session-history>` (no render,
     * no raw-tail trim, no boundary splice, no marker write), and the
     * isSubagent skip in injectM0M1 is lifted so subagent sessions receive
     * the additive knowledge blocks too.
     */
    compactionOff?: boolean;
    /** Provider-side cache-eviction signals for HARD-bust detection. */
    hardSignals?: M0HardSignals;
    workspaceIdentitySet?: WorkspaceIdentitySet;
    beforePhase3ForTest?: () => void;
    /** Runs after the HARD fold's read snapshot and before the mural resolves. */
    afterM0InputsReadForTest?: () => void;
    /** Runs before writer admission, not between m[1] rendering and its writes. */
    beforeCacheCommitForTest?: () => void;
    /**
     * Prepare wire-dependent fold side effects before writer admission, on every
     * retry. The returned callback receives the locked render, validates its tag
     * snapshot and persists writes atomically; it must not traverse the wire.
     */
    onFoldPrepare?: () =>
        | ((
              db: Database,
              rendered: {
                  m0Bytes: Buffer;
                  m1Bytes: Buffer;
                  muralDataUrl: string | null;
              },
          ) => void)
        | undefined;
}

export interface MaterializeDecision {
    value: boolean;
    reason: string | null;
    /** Present only when the system-hash operands triggered this decision. */
    systemHashPrev?: string;
    systemHashNew?: string;
    /** Present only when the canonical model-key operands triggered this decision. */
    m0ModelKeyPrev?: string;
    m0ModelKeyNew?: string;
    /**
     * Present when the decision site compared the cached and live tool-set
     * fingerprints. These operands are observational: a difference never
     * triggers materialization. A null previous value means the cached baseline
     * had no recorded tool-set fingerprint yet.
     */
    m0ToolSetHashPrev?: string | null;
    m0ToolSetHashNew?: string | null;
    toolDefinitionsChange?: ReturnType<typeof describeRequestToolDefinitionChange>;
}

export interface MaterializeM0Result {
    m0Bytes: Buffer;
    m0Text: string;
    m1Bytes: Buffer;
    m1Text: string;
    snapshotMarkers: M0SnapshotMarkers;
    renderedMemoryIds: number[];
}

/**
 * - `applied`: the boundary row was found and everything through it was cut.
 * - `boundary-precedes-window`: the boundary is not in the live array because
 *   the live window starts after it in persisted order (a host window that
 *   starts past the boundary). The summary covers nothing live; nothing is cut.
 * - `refused`: no cut was made this pass and the whole window is served. For a
 *   boundary missing from inside the window this is a counted degraded state
 *   that the next cache-busting pass heals by moving the boundary.
 *
 * Only `applied` proves the trim went through the named boundary; the marker
 * drain relies on that and treats every other status as unproven.
 */
export type PrefixTrimStatus =
    | "not-attempted"
    | "not-required"
    | "applied"
    | "boundary-precedes-window"
    | "refused";

/**
 * Why a `refused` trim made no cut, in the terms a person can act on.
 * - `boundary-not-in-request`: the boundary row is not in the request, and the
 *   request starts at or before it in the host's order, so the rows it covers
 *   cannot be told apart from the rows after it.
 * - `boundary-unordered`: the boundary row is not in the request and the host
 *   store could not order it against the messages that are, or the request
 *   carries the boundary row more than once.
 */
export type PrefixTrimRefusal = "boundary-not-in-request" | "boundary-unordered";

interface PrefixTrimOutcome {
    status: PrefixTrimStatus;
    /** Set only with status `refused`. */
    refusal?: PrefixTrimRefusal;
}

export interface PrefixTrimSourceOrder {
    /** Stable IDs in the exact order supplied by the host before this transform mutates the array. */
    messageIds: readonly string[];
    /** ID-less synthetic users are valid only as one contiguous leading block. */
    syntheticHeadCount: number;
    invalidReason: string | null;
}

export interface InjectM0M1Result {
    servedPrefixRecord?: ServedPrefix<MessageLike>;
    injected: boolean;
    prependedMessageCount: number;
    m0RematerializedThisPass: boolean;
    /** Fresh m[1] rendering, excluding a replay or non-persisted contention fallback. */
    m1Refreshed?: boolean;
    materializationContentionRetryExhausted: boolean;
    /** The replayed history markers did not confirm that the cached pair includes the newest summary. */
    wrapupPublicationUnconfirmed?: boolean;
    decision: MaterializeDecision;
    m0Bytes: Buffer | null;
    m1Text: string | null;
    preparedMessages?: MessageLike[];
    preparedTrimBoundaryId?: string | null;
    preparedTrimBoundaryPartial?: boolean;
    prefixTrimStatus?: PrefixTrimStatus;
    prefixTrimRefusal?: PrefixTrimRefusal;
}

export class MaterializeContentionError extends Error {
    readonly retries: number;
    readonly reason: string;

    constructor(args: { retries?: number; reason?: string } = {}) {
        super(args.reason ?? "m[0] materialization contention");
        this.name = "MaterializeContentionError";
        this.retries = args.retries ?? 0;
        this.reason = args.reason ?? "contention";
    }
}

export class RenderM1InvalidMarkersError extends Error {
    constructor(sessionId: string) {
        super(`Cannot render m[1] for ${sessionId}: missing cached m[0] snapshot markers`);
        this.name = "RenderM1InvalidMarkersError";
    }
}

// Compartment already carries p1..p4, importance, episodeType, legacy (v2 model B).
// Boundary dates are render-only values resolved from OpenCode's message database.
type M0Compartment = Compartment & {
    startDate?: string | null;
    endDate?: string | null;
};

/**
 * The boundary (OpenCode message id) covered by a compartment set rendered into
 * m[0]+m[1] — the end message id of the newest compartment that has one, or
 * null when none does. Newer compartments without an end id (legacy rows, or
 * rows carried into a forked session) cannot be placed, so the rows after the
 * boundary stay raw rather than the whole window. The input is ordered
 * `sequence ASC`.
 */
function lastCompartmentBoundaryId(compartments: readonly M0Compartment[]): string | null {
    return newestCompartmentEndId(compartments);
}

function newestCompartmentEndId(compartments: readonly Compartment[]): string | null {
    for (let index = compartments.length - 1; index >= 0; index -= 1) {
        const id = compartments[index]?.endMessageId;
        if (typeof id === "string" && id.length > 0) return id;
    }
    return null;
}

const DEFAULT_HISTORY_BUDGET_TOKENS = 60_000;
export const DEFAULT_MEMORY_BUDGET_TOKENS = 8_000;

function renderBudgetIdentity(
    memoryBudget?: number,
    historyBudget?: number,
    historyPolicy?: string,
): string {
    return `m${memoryBudget ?? DEFAULT_MEMORY_BUDGET_TOKENS}-h${historyPolicy ?? historyBudget ?? DEFAULT_HISTORY_BUDGET_TOKENS}`;
}

export const DEFAULT_USER_PROFILE_BUDGET_TOKENS = 4_000;
const MAX_FORCED_MEMORIES_PER_DELTA = 10;
const M0_EMPTY_BODY = "<session-history></session-history>";
const M1_EMPTY_PLACEHOLDER =
    "<session-history-since>(no new content since last materialization)</session-history-since>";

type ProjectDocsRender = { renderedBlock: string; canonicalHash: string };
const EMPTY_PROJECT_DOCS: ProjectDocsRender = { renderedBlock: "", canonicalHash: "" };

function readProjectDocsForM0(projectDirectory: string, injectDocs?: boolean): ProjectDocsRender {
    return projectDirectory && injectDocs !== false
        ? readProjectDocsCanonical(projectDirectory)
        : EMPTY_PROJECT_DOCS;
}

export interface WorkspaceRenderContext {
    identities: string[];
    expandedIdentities: string[];
    ownIdentities: string[];
    shareCategories: string[] | null;
    namesByIdentity: Map<string, string>;
    canonicalIdentityByStoredPath: Map<string, string>;
    isWorkspaced: boolean;
}

export interface MemoryRenderOptions {
    sourceNameByMemoryId?: ReadonlyMap<number, string>;
}

export function resolveWorkspaceRenderContext(args: {
    db: Database;
    projectPath?: string;
    workspaceIdentitySet?: WorkspaceIdentitySet;
}): WorkspaceRenderContext {
    if (!args.projectPath) {
        return {
            identities: [],
            expandedIdentities: [],
            ownIdentities: [],
            shareCategories: null,
            namesByIdentity: new Map(),
            canonicalIdentityByStoredPath: new Map(),
            isWorkspaced: false,
        };
    }
    const identitySet =
        args.workspaceIdentitySet ?? resolveWorkspaceIdentitySet(args.db, args.projectPath);
    const isWorkspaced = identitySet.identities.length > 1;
    const expanded = expandWorkspaceIdentitySetWithAliases(args.db, identitySet.identities);
    const expandedIdentities = isWorkspaced ? expanded.expandedIdentities : identitySet.identities;
    const canonicalIdentityByStoredPath = isWorkspaced
        ? expanded.canonicalIdentityByStoredPath
        : new Map(identitySet.identities.map((identity) => [identity, identity]));
    let ownIdentities = expandedIdentities.filter(
        (identity) => canonicalIdentityByStoredPath.get(identity) === args.projectPath,
    );
    if (ownIdentities.length === 0 && expandedIdentities.includes(args.projectPath)) {
        ownIdentities = [args.projectPath];
    }
    return {
        identities: identitySet.identities,
        expandedIdentities,
        ownIdentities,
        shareCategories: isWorkspaced
            ? resolveWorkspaceShareCategories(args.db, args.projectPath)
            : null,
        namesByIdentity: identitySet.namesByIdentity,
        canonicalIdentityByStoredPath,
        isWorkspaced,
    };
}

export function sourceNamesForMemories(args: {
    memories: readonly Memory[];
    projectPath?: string;
    workspace: WorkspaceRenderContext;
}): Map<number, string> | undefined {
    if (!args.projectPath || !args.workspace.isWorkspaced) return undefined;
    const names = new Map<number, string>();
    for (const memory of args.memories) {
        const source = sourceNameForMemory(
            memory.projectPath,
            args.projectPath,
            args.workspace.identities,
            args.workspace.namesByIdentity,
            args.workspace.canonicalIdentityByStoredPath,
        );
        if (source) names.set(memory.id, source);
    }
    return names.size > 0 ? names : undefined;
}

export function readM0ProjectMemories(
    db: Database,
    projectPath: string,
    workspace: WorkspaceRenderContext,
    at = Date.now(),
): Memory[] {
    return workspace.isWorkspaced
        ? getMemoriesByProjects(
              db,
              workspace.expandedIdentities,
              ["active", "permanent"],
              at,
              workspace.ownIdentities,
              workspace.shareCategories,
          )
        : getMemoriesByProject(db, projectPath, ["active", "permanent"], at);
}

function memoryCanonicalIdentity(memory: Memory, workspace: WorkspaceRenderContext): string | null {
    return resolveStoredPathWorkspaceIdentity(
        memory.projectPath,
        workspace.identities,
        workspace.canonicalIdentityByStoredPath,
    );
}

function memoryRenderOrder(left: Memory, right: Memory): number {
    const leftPriority = V2_MEMORY_CATEGORIES.indexOf(
        left.category as (typeof V2_MEMORY_CATEGORIES)[number],
    );
    const rightPriority = V2_MEMORY_CATEGORIES.indexOf(
        right.category as (typeof V2_MEMORY_CATEGORIES)[number],
    );
    if (leftPriority >= 0 || rightPriority >= 0) {
        if (leftPriority < 0) return 1;
        if (rightPriority < 0) return -1;
        if (leftPriority !== rightPriority) return leftPriority - rightPriority;
    } else if (left.category !== right.category) {
        return left.category < right.category ? -1 : 1;
    }
    return left.id - right.id;
}

const maxCompartmentSeqStatements = new WeakMap<Database, PreparedStatement>();
const maxMemoryIdStatements = new WeakMap<Database, PreparedStatement>();
const legacyCompartmentCountStatements = new WeakMap<Database, PreparedStatement>();
const markerChangeProbeStatements = new WeakMap<Database, PreparedStatement>();
const markerChangeProbeWithoutMemoryStatements = new WeakMap<Database, PreparedStatement>();
const markerReadCaches = new WeakMap<Database, BoundedSessionMap<MarkerReadCacheEntry>>();
const m0CompartmentStatements = new WeakMap<Database, PreparedStatement>();
const newCompartmentStatements = new WeakMap<Database, PreparedStatement>();

function cachedStatement(
    cache: WeakMap<Database, PreparedStatement>,
    db: Database,
    sql: string,
): PreparedStatement {
    let stmt = cache.get(db);
    if (!stmt) {
        stmt = db.prepare(sql);
        cache.set(db, stmt);
    }
    return stmt;
}

function numberFromRow(row: unknown, key: string): number {
    if (!row || typeof row !== "object") return 0;
    const value = (row as Record<string, unknown>)[key];
    return typeof value === "number" && Number.isFinite(value) ? value : 0;
}

function getMaxCompartmentSeq(db: Database, sessionId: string): number {
    const row = cachedStatement(
        maxCompartmentSeqStatements,
        db,
        "SELECT COALESCE(MAX(sequence), -1) AS s FROM compartments WHERE session_id = ?",
    ).get(sessionId);
    // -1 for an empty session, the real max sequence (>= 0) otherwise. The -1
    // sentinel is < 0 so it is distinct from the first real compartment (seq 0):
    // renderM1's readNewCompartments filters `sequence > maxSeq`, so an empty m[0]
    // baseline (maxCompartmentSeq = -1) includes the first compartment (seq 0) in
    // m[1]. New compartments are an m[1] delta, never a mustMaterialize trigger.
    return numberFromRow(row, "s");
}

function getMaxMemoryId(
    db: Database,
    projectPath: string | undefined,
    expiryCutoff: number = Date.now(),
): number {
    if (!projectPath) return 0;
    const row = cachedStatement(
        maxMemoryIdStatements,
        db,
        `SELECT COALESCE(MAX(id), 0) AS max_id
           FROM memories
          WHERE project_path = ?
            AND status IN ('active', 'permanent')
            AND (expires_at IS NULL OR expires_at > ?)`,
    ).get(projectPath, expiryCutoff);
    return numberFromRow(row, "max_id");
}

// v2: session_facts is retired as a render source (facts = promoted memories).
// The m[0] snapshot keeps a sessionFactsVersion field for shape stability, but
// it is pinned to 0 so fact changes never drive m[0] re-materialization —
// rendered bytes no longer depend on session_facts. (Avoids wasted rebuilds.)
// session_facts is a retired table (facts are promoted memories now); this
// branch is kept inert-safe but never fires. Do NOT rewire facts through here.
// The retired table remains for older TUI readers; remove it only when those readers are unsupported.
function getSessionFactsVersion(_db: Database, _sessionId: string): number {
    return 0;
}

function getUpgradeState(db: Database, sessionId: string): string | null {
    const row = cachedStatement(
        legacyCompartmentCountStatements,
        db,
        "SELECT COUNT(*) AS count FROM compartments WHERE session_id = ? AND legacy = 1",
    ).get(sessionId);
    return numberFromRow(row, "count") > 0 ? "legacy" : "ready";
}

function getProjectMemoryEpoch(db: Database, projectPath: string | undefined): number {
    if (!projectPath) return 0;
    return getProjectState(db, projectPath)?.projectMemoryEpoch ?? 0;
}

function getGlobalUserProfileVersion(db: Database): number {
    return getProjectState(db, GLOBAL_USER_PROFILE_PROJECT_PATH)?.projectUserProfileVersion ?? 0;
}

interface M0SnapshotMarkerReadArgs {
    db: Database;
    sessionId: string;
    projectPath?: string;
    projectDirectory?: string;
    injectDocs?: boolean;
    /** False suppresses the profile and mural surfaces alongside project memory. */
    memoryEnabled?: boolean;
    muralEnabled?: boolean;
    memoryInjectionBudgetTokens?: number;
    historyBudgetTokens?: number;
    historyBudgetPolicyIdentity?: string;
    hardSignals?: M0HardSignals;
    workspaceIdentitySet?: WorkspaceIdentitySet;
    /**
     * False on a non-HARD decision: the memory-id and memory-mutation heads are not read
     * and come back as 0. Only a HARD fold's markers carry them, as its watermarks.
     */
    memoryWatermarks?: boolean;
}

interface MarkerChangeProbe {
    projectMemoryEpoch: number;
    projectUserProfileVersion: number;
    maxCompartmentSeq: number;
    legacyCompartmentCount: number;
    maxMemoryId: number;
    maxMutationId: number;
    maxMemoryMutationId: number;
    workspaceSignature: string;
    workspaceEpochSignature: string;
    aliasSignature: string;
}

interface MarkerReadCacheEntry {
    markers: M0SnapshotMarkers;
    probe: MarkerChangeProbe;
    workspace: WorkspaceRenderContext;
    workspaceIdentity: string;
}

interface MarkerChangeProbeRow {
    project_memory_epoch: number;
    project_user_profile_version: number;
    max_compartment_seq: number;
    legacy_compartment_count: number;
    max_memory_id: number;
    max_mutation_id: number;
    max_memory_mutation_id: number;
    workspace_signature: string;
    workspace_epoch_signature: string;
    alias_signature: string;
}

// The memory-id and memory-mutation heads of the marker probe. Only a HARD fold reads
// them: they become the fold's watermarks. A non-HARD pass decides nothing from them (a
// busting SOFT renders no memory rows), so its probe selects constant zeros instead and
// never touches memories or memory_mutation_log. The expiry parameter stays bound so both
// variants take the same arguments.
const MAX_MEMORY_ID_PROBE = `      COALESCE((
        SELECT MAX(memory.id)
          FROM memories AS memory
         WHERE memory.project_path IN (SELECT project_path FROM expanded)
           AND memory.status IN ('active', 'permanent')
           AND (memory.expires_at IS NULL OR memory.expires_at > ?)
           AND (
             memory.project_path IN (SELECT project_path FROM own)
             OR (
               memory.shareable = 1
               AND memory.scope IN ('project', 'ecosystem', 'universe')
               AND memory.category IN (SELECT category FROM shared)
             )
           )
      ), 0) AS max_memory_id,`;
const MAX_MEMORY_MUTATION_ID_PROBE = `      COALESCE((
        SELECT MAX(id)
          FROM memory_mutation_log
         WHERE project_path IN (SELECT project_path FROM expanded)
      ), 0) AS max_memory_mutation_id,`;

const markerChangeProbeSql = (memoryWatermarks: boolean) => `
    WITH
      expanded(project_path) AS (SELECT CAST(value AS TEXT) FROM json_each(?)),
      own(project_path) AS (SELECT CAST(value AS TEXT) FROM json_each(?)),
      shared(category) AS (SELECT CAST(value AS TEXT) FROM json_each(?)),
      canonical(project_path) AS (SELECT CAST(value AS TEXT) FROM json_each(?))
    SELECT
      COALESCE((
        SELECT project_memory_epoch FROM project_state WHERE project_path = ?
      ), 0) AS project_memory_epoch,
      COALESCE((
        SELECT project_user_profile_version FROM project_state WHERE project_path = ?
      ), 0) AS project_user_profile_version,
      COALESCE((
        SELECT MAX(sequence) FROM compartments WHERE session_id = ?
      ), -1) AS max_compartment_seq,
      (
        SELECT COUNT(*) FROM compartments WHERE session_id = ? AND legacy = 1
      ) AS legacy_compartment_count,
${memoryWatermarks ? MAX_MEMORY_ID_PROBE : "      (SELECT 0 WHERE ? IS NOT NULL) AS max_memory_id,"}
      COALESCE((
        SELECT MAX(id) FROM m0_mutation_log WHERE session_id = ?
      ), 0) AS max_mutation_id,
${memoryWatermarks ? MAX_MEMORY_MUTATION_ID_PROBE : "      0 AS max_memory_mutation_id,"}
      COALESCE((
        SELECT GROUP_CONCAT(signature, char(30))
          FROM (
            SELECT member.workspace_id || char(31) || member.project_path || char(31) ||
                   member.display_name || char(31) || member.display_path || char(31) ||
                   workspace.share_categories AS signature
              FROM workspace_members AS anchor
              JOIN workspace_members AS member ON member.workspace_id = anchor.workspace_id
              JOIN workspaces AS workspace ON workspace.id = member.workspace_id
             WHERE anchor.project_path = ?
             ORDER BY member.workspace_id, member.project_path
          )
      ), '') AS workspace_signature,
      COALESCE((
        SELECT GROUP_CONCAT(signature, char(30))
          FROM (
            SELECT canonical.project_path || char(31) ||
                   COALESCE(state.project_memory_epoch, 0) AS signature
              FROM canonical
              LEFT JOIN project_state AS state ON state.project_path = canonical.project_path
             ORDER BY canonical.project_path
          )
      ), '') AS workspace_epoch_signature,
      COALESCE((
        SELECT GROUP_CONCAT(signature, char(30))
          FROM (
            SELECT alias.old_project_path || char(31) || alias.new_project_path AS signature
              FROM v22_identity_rekey_map AS alias
             WHERE alias.new_project_path IN (SELECT project_path FROM canonical)
             ORDER BY alias.old_project_path, alias.new_project_path
          )
      ), '') AS alias_signature`;

function workspaceIdentity(workspace: WorkspaceRenderContext): string {
    return JSON.stringify({
        identities: workspace.identities,
        expandedIdentities: workspace.expandedIdentities,
        ownIdentities: workspace.ownIdentities,
        shareCategories: workspace.shareCategories,
        names: [...workspace.namesByIdentity].sort(([left], [right]) => left.localeCompare(right)),
    });
}

function markerReadCacheKey(args: M0SnapshotMarkerReadArgs): string {
    const suppliedWorkspace = args.workspaceIdentitySet
        ? JSON.stringify({
              identities: args.workspaceIdentitySet.identities,
              names: [...args.workspaceIdentitySet.namesByIdentity].sort(([left], [right]) =>
                  left.localeCompare(right),
              ),
          })
        : "auto";
    return `${args.sessionId}\u0000${args.projectPath ?? ""}\u0000${suppliedWorkspace}\u0000${args.memoryWatermarks !== false}`;
}

function getMarkerReadCache(db: Database): BoundedSessionMap<MarkerReadCacheEntry> {
    let cache = markerReadCaches.get(db);
    if (!cache) {
        cache = new BoundedSessionMap<MarkerReadCacheEntry>(100);
        markerReadCaches.set(db, cache);
    }
    return cache;
}

function readMarkerChangeProbe(
    args: M0SnapshotMarkerReadArgs,
    workspace: WorkspaceRenderContext,
): MarkerChangeProbe {
    const memoryWatermarks = args.memoryWatermarks !== false;
    const statement = cachedStatement(
        memoryWatermarks ? markerChangeProbeStatements : markerChangeProbeWithoutMemoryStatements,
        args.db,
        markerChangeProbeSql(memoryWatermarks),
    );
    const row = statement.get(
        JSON.stringify(workspace.expandedIdentities),
        JSON.stringify(workspace.ownIdentities),
        JSON.stringify(workspace.shareCategories ?? []),
        JSON.stringify(workspace.identities),
        args.projectPath ?? "",
        GLOBAL_USER_PROFILE_PROJECT_PATH,
        args.sessionId,
        args.sessionId,
        Date.now(),
        args.sessionId,
        args.projectPath ?? "",
    ) as MarkerChangeProbeRow;
    return {
        projectMemoryEpoch: row.project_memory_epoch,
        projectUserProfileVersion: row.project_user_profile_version,
        maxCompartmentSeq: row.max_compartment_seq,
        legacyCompartmentCount: row.legacy_compartment_count,
        maxMemoryId: row.max_memory_id,
        maxMutationId: row.max_mutation_id,
        maxMemoryMutationId: row.max_memory_mutation_id,
        workspaceSignature: row.workspace_signature,
        workspaceEpochSignature: row.workspace_epoch_signature,
        aliasSignature: row.alias_signature,
    };
}

function markerChangeProbeEquals(left: MarkerChangeProbe, right: MarkerChangeProbe): boolean {
    return (
        left.projectMemoryEpoch === right.projectMemoryEpoch &&
        left.projectUserProfileVersion === right.projectUserProfileVersion &&
        left.maxCompartmentSeq === right.maxCompartmentSeq &&
        left.legacyCompartmentCount === right.legacyCompartmentCount &&
        left.maxMemoryId === right.maxMemoryId &&
        left.maxMutationId === right.maxMutationId &&
        left.maxMemoryMutationId === right.maxMemoryMutationId &&
        left.workspaceSignature === right.workspaceSignature &&
        left.workspaceEpochSignature === right.workspaceEpochSignature &&
        left.aliasSignature === right.aliasSignature
    );
}

function readCurrentM0SnapshotMarkersUncached(args: M0SnapshotMarkerReadArgs): {
    markers: M0SnapshotMarkers;
    workspace: WorkspaceRenderContext;
} {
    const hard = args.hardSignals ?? EMPTY_HARD_SIGNALS;
    const materializedAt = Date.now();
    const workspace = resolveWorkspaceRenderContext({
        db: args.db,
        projectPath: args.projectPath,
        workspaceIdentitySet: args.workspaceIdentitySet,
    });
    return {
        workspace,
        markers: {
            projectMemoryEpoch: getProjectMemoryEpoch(args.db, args.projectPath),
            workspaceFingerprint: workspace.isWorkspaced
                ? computeWorkspaceEpochFingerprint(args.db, workspace.identities)
                : null,
            projectUserProfileVersion: getGlobalUserProfileVersion(args.db),
            maxCompartmentSeq: getMaxCompartmentSeq(args.db, args.sessionId),
            maxMemoryId:
                args.memoryWatermarks === false
                    ? 0
                    : workspace.isWorkspaced
                      ? getMaxMemoryIdForProjects(
                            args.db,
                            workspace.expandedIdentities,
                            workspace.ownIdentities,
                            workspace.shareCategories,
                            materializedAt,
                        )
                      : getMaxMemoryId(args.db, args.projectPath, materializedAt),
            maxMutationId: getMaxM0MutationId(args.db, args.sessionId) ?? 0,
            maxMemoryMutationId:
                args.memoryWatermarks === false
                    ? 0
                    : workspace.isWorkspaced
                      ? (getMaxMemoryMutationIdForProjects(args.db, workspace.expandedIdentities) ??
                        0)
                      : args.projectPath
                        ? (getMaxMemoryMutationId(args.db, args.projectPath) ?? 0)
                        : 0,
            // Project docs are not a materialization trigger. The HARD renderer
            // replaces this placeholder with the hash of the bytes it actually read.
            projectDocsHash: "",
            materializedAt,
            sessionFactsVersion: getSessionFactsVersion(args.db, args.sessionId),
            upgradeState: getUpgradeState(args.db, args.sessionId),
            compartmentRenderEpoch: COMPARTMENT_RENDER_EPOCH,
            memoryRenderEpoch: MEMORY_RENDER_FORMAT_EPOCH,
            systemHash: hard.systemHash,
            toolSetHash: hard.toolSetHash ?? "",
            toolDefinitionsHash: hard.toolDefinitionsHash ?? null,
            modelKey: piModelRefToCanonical(hard.modelKey),
            projectIdentity: args.projectPath ?? null,
            muralEnabled: args.memoryEnabled !== false && args.muralEnabled === true,
            renderBudgetIdentity: renderBudgetIdentity(
                args.memoryInjectionBudgetTokens,
                args.historyBudgetTokens,
                args.historyBudgetPolicyIdentity,
            ),
            renderedBudgets: renderedBudgetSnapshot(
                args.memoryInjectionBudgetTokens ?? DEFAULT_MEMORY_BUDGET_TOKENS,
                args.historyBudgetTokens ?? DEFAULT_HISTORY_BUDGET_TOKENS,
            ),
        },
    };
}

function refreshVolatileMarkerInputs(
    markers: M0SnapshotMarkers,
    args: M0SnapshotMarkerReadArgs,
): M0SnapshotMarkers {
    const hard = args.hardSignals ?? EMPTY_HARD_SIGNALS;
    return {
        ...markers,
        materializedAt: Date.now(),
        systemHash: hard.systemHash,
        toolSetHash: hard.toolSetHash ?? "",
        toolDefinitionsHash: hard.toolDefinitionsHash ?? null,
        modelKey: hard.modelKey,
        projectIdentity: args.projectPath ?? null,
        muralEnabled: args.memoryEnabled !== false && args.muralEnabled === true,
        renderBudgetIdentity: renderBudgetIdentity(
            args.memoryInjectionBudgetTokens,
            args.historyBudgetTokens,
            args.historyBudgetPolicyIdentity,
        ),
        renderedBudgets: renderedBudgetSnapshot(
            args.memoryInjectionBudgetTokens ?? DEFAULT_MEMORY_BUDGET_TOKENS,
            args.historyBudgetTokens ?? DEFAULT_HISTORY_BUDGET_TOKENS,
        ),
    };
}

/**
 * Read the current marker set while keeping the steady-state decision to one query.
 *
 * Completeness is based on the values the full read observes, not writer heuristics:
 * the probe reads project/global state, compartment sequence and legacy count,
 * filtered memory and memory-mutation maxima, and the session m0-mutation maximum.
 * Its workspace signatures include current membership, names, sharing policy,
 * aliases, and every member epoch. Therefore historian publishes, all memory
 * additions/mutations/classification changes, m0 mutations, epoch/profile bumps,
 * membership transitions, alias writes, and legacy upgrades change at least one
 * probe field. `sessionFactsVersion` is intentionally absent because its getter is
 * pinned to zero and no longer renders. Project docs are intentionally absent too:
 * edits join the next natural HARD fold rather than triggering one.
 * A changed field falls through to the authoritative multi-read implementation.
 */
export function readCurrentM0SnapshotMarkers(args: M0SnapshotMarkerReadArgs): M0SnapshotMarkers {
    const cache = getMarkerReadCache(args.db);
    const cacheKey = markerReadCacheKey(args);
    const cached = cache.get(cacheKey);
    if (cached) {
        const probe = readMarkerChangeProbe(args, cached.workspace);
        if (markerChangeProbeEquals(probe, cached.probe)) {
            return refreshVolatileMarkerInputs(cached.markers, args);
        }

        const fresh = readCurrentM0SnapshotMarkersUncached(args);
        const freshWorkspaceIdentity = workspaceIdentity(fresh.workspace);
        const freshProbe =
            freshWorkspaceIdentity === cached.workspaceIdentity
                ? probe
                : readMarkerChangeProbe(args, fresh.workspace);
        cache.set(cacheKey, {
            markers: fresh.markers,
            probe: freshProbe,
            workspace: fresh.workspace,
            workspaceIdentity: freshWorkspaceIdentity,
        });
        return fresh.markers;
    }

    const fresh = readCurrentM0SnapshotMarkersUncached(args);
    cache.set(cacheKey, {
        markers: fresh.markers,
        probe: readMarkerChangeProbe(args, fresh.workspace),
        workspace: fresh.workspace,
        workspaceIdentity: workspaceIdentity(fresh.workspace),
    });
    return fresh.markers;
}

function snapshotMarkersFromCachedM0(state: M0M1State): M0SnapshotMarkers | null {
    if (!state.cachedM0Bytes) return null;
    const cachedUpgradeIdentity = decodeCachedM0UpgradeIdentity(state.cachedM0UpgradeState);
    if (state.cachedM0ProjectMemoryEpoch === null) return null;
    if (state.cachedM0ProjectUserProfileVersion === null) return null;
    if (state.cachedM0MaxCompartmentSeq === null) return null;
    if (state.cachedM0MaxMemoryId === null) return null;
    if (state.cachedM0MaxMutationId === null) return null;
    if (state.cachedM0MaxMemoryMutationId === null) return null;
    if (state.cachedM0SessionFactsVersion === null) return null;
    return {
        projectMemoryEpoch: state.cachedM0ProjectMemoryEpoch,
        workspaceFingerprint: state.cachedM0WorkspaceFingerprint,
        projectUserProfileVersion: state.cachedM0ProjectUserProfileVersion,
        maxCompartmentSeq: state.cachedM0MaxCompartmentSeq,
        maxMemoryId: state.cachedM0MaxMemoryId,
        maxMutationId: state.cachedM0MaxMutationId,
        maxMemoryMutationId: state.cachedM0MaxMemoryMutationId,
        projectDocsHash: state.cachedM0ProjectDocsHash ?? "",
        materializedAt: state.cachedM0MaterializedAt ?? 0,
        scoreSelectionWatermark: state.cachedM0ScoreSelectionWatermark ?? 0,
        sessionFactsVersion: state.cachedM0SessionFactsVersion,
        upgradeState: cachedUpgradeIdentity.upgradeState,
        compartmentRenderEpoch: cachedUpgradeIdentity.compartmentRenderEpoch,
        memoryRenderEpoch: cachedUpgradeIdentity.memoryRenderEpoch,
        systemHash: state.cachedM0SystemHash ?? "",
        toolSetHash: state.cachedM0ToolSetHash ?? "",
        toolDefinitionsHash: readCachedM0ToolDefinitionsHash(state.cachedM0UpgradeState),
        modelKey: state.cachedM0ModelKey ?? "",
        projectIdentity: state.cachedM0ProjectIdentity ?? null,
        muralHash: state.cachedM0MuralHash ?? null,
        muralEnabled: cachedUpgradeIdentity.muralEnabled,
        renderBudgetIdentity: cachedUpgradeIdentity.renderBudgetIdentity,
        renderedBudgets: cachedUpgradeIdentity.renderedBudgets,
    };
}

/**
 * The materialization decision, organized around the bust taxonomy:
 *
 *   SOFT+  — defer pass, nothing new: replay m[0] AND m[1] byte-identical.
 *   SOFT   — exec / deferred-consume pass: m[1] re-renders (new compartments,
 *            new memories, new user-profile ride the m[1] delta), m[0] stays.
 *   HARD   — the bytes before the conversation changed (model, system prompt or
 *            tools changed, a host compaction) OR a genuine m[0] *content*
 *            marker changed: fold m[1] into m[0], re-run decay, reset m[1]. An
 *            expired provider cache (idle past the TTL) is not HARD: the same
 *            bytes are replayed, as on a warm cache.
 *
 * `mustMaterialize` returns true ONLY for HARD. New compartments and additive
 * user-profile/memory changes are deliberately NOT triggers — they are m[1]
 * deltas (see renderM1) and must never mutate the m[0] baseline. That is the
 * whole point of the m[0]=frozen-prefix / m[1]=volatile-delta split: a routine
 * historian publish must keep the Anthropic prompt-cache prefix intact.
 */
const MEMORY_DERIVED_BLOCK_PATTERN =
    /<(?:project-memory|user-profile|new-user-profile|memory-updates|memory-mural)(?:>|\s)/;

function cachedMemoryDerivedSurfacePresent(state: M0M1State): boolean {
    return [state.cachedM0Bytes, state.cachedM1Bytes].some(
        (bytes) => bytes !== null && MEMORY_DERIVED_BLOCK_PATTERN.test(bytes.toString("utf8")),
    );
}

export function mustMaterialize(args: {
    db: Database;
    sessionId: string;
    state: M0M1State;
    projectPath?: string;
    projectDirectory?: string;
    hardSignals?: M0HardSignals;
    workspaceIdentitySet?: WorkspaceIdentitySet;
    injectDocs?: boolean;
    /** False suppresses the profile and mural surfaces alongside project memory. */
    memoryEnabled?: boolean;
    muralEnabled?: boolean;
    memoryInjectionBudgetTokens?: number;
    historyBudgetTokens?: number;
    historyBudgetPolicyIdentity?: string;
}): MaterializeDecision {
    if (!args.state.cachedM0Bytes) return { value: true, reason: "first_render" };
    if (!args.state.cachedM1Bytes) return { value: true, reason: "cached_m1_missing" };
    const hard = args.hardSignals ?? EMPTY_HARD_SIGNALS;
    // `current.workspaceFingerprint` is resolved inside readCurrentM0SnapshotMarkers
    // (it resolves its own workspace context); the later workspace-identity HARD
    // gate compares it with the cached fingerprint, so no local context is needed.
    // The materialization decision reads no memory or mutation-log head: none of its HARD triggers uses them.
    const current = readCurrentM0SnapshotMarkers({ ...args, memoryWatermarks: false });
    const cachedUpgradeIdentity = decodeCachedM0UpgradeIdentity(args.state.cachedM0UpgradeState);

    // The system-prompt hook runs after the message transform, so its changed hash
    // reaches this decision one pass late. A memory-off process must not replay one
    // request of the old memory-bearing m[0]/m[1] while waiting for that signal.
    // The rendered bytes make this transition self-consuming without another
    // durable flag: once suppressed, the next pass finds no memory-derived block.
    if (args.memoryEnabled === false && cachedMemoryDerivedSurfacePresent(args.state)) {
        return { value: true, reason: "render_config:memory_disabled" };
    }

    // Renderer-format changes must fold cached m[0] once before sanitized bytes can
    // mix with a stale baseline. Persisting the new component consumes this trigger.
    if (cachedUpgradeIdentity.compartmentRenderEpoch !== current.compartmentRenderEpoch) {
        return { value: true, reason: "compartment_render_epoch" };
    }
    // The memory-render epoch is intentionally NOT compared here. Selection changes
    // affect m[0] bytes only when the next natural HARD rebuilds the frozen prefix.
    // Null components are legacy rows encoded before mural/budget joined the
    // identity: adopt silently (the values persist on the next natural HARD)
    // rather than folding the whole fleet once at upgrade. Only a real change
    // against a RECORDED component triggers.
    if (
        cachedUpgradeIdentity.muralEnabled !== null &&
        cachedUpgradeIdentity.muralEnabled !== current.muralEnabled
    ) {
        return {
            value: true,
            reason: `render_config:mural(${cachedUpgradeIdentity.muralEnabled}→${current.muralEnabled})`,
        };
    }
    if (
        cachedUpgradeIdentity.renderBudgetIdentity !== null &&
        current.renderBudgetIdentity != null &&
        renderBudgetIdentityChanged(
            cachedUpgradeIdentity.renderBudgetIdentity,
            current.renderBudgetIdentity,
        )
    ) {
        return {
            value: true,
            reason: `render_config:budget(${cachedUpgradeIdentity.renderBudgetIdentity}→${current.renderBudgetIdentity})`,
        };
    }

    const budgetShrinkReason = renderedBudgetShrinkReason(
        cachedUpgradeIdentity.renderedBudgets,
        current.renderedBudgets,
    );
    if (budgetShrinkReason) return { value: true, reason: budgetShrinkReason };

    // ── HARD: provider-side cache eviction (the cache was already dead) ──
    // Folding m[1] into m[0] here is "free" — the prefix is being re-cached
    // regardless. A non-empty current signal that differs from the captured
    // baseline marker means a real change; an empty current signal means
    // "unknown this pass" and is never treated as a change (avoids spurious
    // folds before the signal is known).
    const canonicalHardModelKey = piModelRefToCanonical(hard.modelKey);
    const canonicalCachedModelKey = piModelRefToCanonical(args.state.cachedM0ModelKey ?? "");
    if (canonicalHardModelKey !== "" && canonicalHardModelKey !== canonicalCachedModelKey) {
        return {
            value: true,
            reason: "model_change",
            m0ModelKeyPrev: canonicalCachedModelKey,
            m0ModelKeyNew: canonicalHardModelKey,
        };
    }
    const cachedSystemHash = args.state.cachedM0SystemHash ?? "";
    if (hard.systemHash !== "" && hard.systemHash !== cachedSystemHash) {
        return {
            value: true,
            reason: "system_hash",
            systemHashPrev: cachedSystemHash,
            systemHashNew: hard.systemHash,
        };
    }
    const liveDefinitionsHash = hard.toolDefinitionsHash;
    if (liveDefinitionsHash) {
        const cachedDefinitionsHash = readCachedM0ToolDefinitionsHash(
            args.state.cachedM0UpgradeState,
        );
        if (
            !cachedDefinitionsHash ||
            needsRequestToolIdentityAdoption(cachedDefinitionsHash, liveDefinitionsHash)
        ) {
            // Upgraded baselines cannot tell us what tools they served. Seed the
            // comparison without rebuilding or changing a single served byte.
            const previousIdentity = args.state.cachedM0UpgradeState;
            const adoptedIdentity = withCachedM0ToolDefinitionsHash(
                previousIdentity,
                liveDefinitionsHash,
            );
            const adopted = args.db
                .prepare(
                    `INSERT INTO session_render_cache (session_id, cache_key, value)
                     SELECT session_id, 'cached_m0_upgrade_state', ? FROM session_meta
                     WHERE session_id = ? AND ${sessionRenderCacheValueSql("cached_m0_upgrade_state")} IS ?
                     ON CONFLICT(session_id, cache_key) DO UPDATE SET value = excluded.value
                     WHERE value IS ?`,
                )
                .run(adoptedIdentity, args.sessionId, previousIdentity, previousIdentity);
            // A concurrent fold owns its whole snapshot. Never overwrite its
            // renderer/budget/selection markers with an older adoption read.
            if (adopted.changes > 0) args.state.cachedM0UpgradeState = adoptedIdentity;
        } else if (cachedDefinitionsHash !== liveDefinitionsHash) {
            return {
                value: true,
                reason: "tool_definitions",
                toolDefinitionsChange: describeRequestToolDefinitionChange(
                    cachedDefinitionsHash,
                    liveDefinitionsHash,
                ),
            };
        }
    }
    // The names-only hash can be process-global on OpenCode 1. It remains
    // attribution only so unrelated sessions cannot trigger each other.
    // Preserve the actual operands from this decision site for a later query.
    const liveToolSetHash = hard.toolSetHash ?? "";
    const toolSetHashComparison =
        liveToolSetHash !== ""
            ? {
                  m0ToolSetHashPrev: args.state.cachedM0ToolSetHash,
                  m0ToolSetHashNew: liveToolSetHash,
              }
            : null;
    const withToolSetHashComparison = (decision: MaterializeDecision): MaterializeDecision =>
        toolSetHashComparison ? { ...decision, ...toolSetHashComparison } : decision;
    // An idle expiry (cacheExpired) is deliberately not a trigger. When only the
    // provider forgot the cache, the bytes before the conversation are unchanged:
    // resending them keeps every signed thinking block valid, and the provider
    // re-reads the same prefix whether or not m[0] is re-rendered. Folding there
    // would only cost the agent its reasoning and land drops early.
    //
    // A native host compaction replaced the window after the last fold. The host
    // summary now stands in for the history before its retained tail, and the
    // stored baseline boundary still points at a row the host no longer serves.
    // The compaction already changed everything after the cached prefix, so the
    // re-anchoring fold rides that change. Self-consuming: after the fold,
    // materializedAt is newer than the summary.
    const hostCompaction = hard.hostCompaction;
    if (
        hostCompaction !== undefined &&
        hostCompaction.completedAt > (args.state.cachedM0MaterializedAt ?? 0)
    ) {
        return withToolSetHashComparison({ value: true, reason: "host_compaction" });
    }

    // ── HARD: genuine m[0] CONTENT change (the rendered baseline bytes differ) ──
    if (current.projectIdentity !== null) {
        const cachedProjectIdentity = args.state.cachedM0ProjectIdentity ?? null;
        // Old prefixes have no proven owner. Neither guess one without replacing
        // their bytes nor force a fold solely to populate the ownership field.
        if (cachedProjectIdentity !== null && cachedProjectIdentity !== current.projectIdentity) {
            return withToolSetHashComparison({ value: true, reason: "project_change" });
        }
    }

    // External memory and workspace changes never request a baseline rebuild
    // (HARD). Dashboard log payloads join the delta only when a refresh (SOFT)
    // is already authorized, then remain frozen until that baseline rebuild.
    // NOTE: project_user_profile_version is deliberately NOT a trigger. Additive
    // user-profile promotions surface in m[1] via renderM1's <new-user-profile>
    // delta (version-watermark), exactly like new compartments and memories. A
    // version change must not fold m[0]; the delta reconciles into m[0] on the
    // next HARD fold. Destructive profile edits use the same held delta.
    //
    // NOTE: max_compartment_seq is deliberately NOT a trigger. New compartments
    // are the canonical m[1] delta (renderM1 -> readNewCompartments WHERE
    // sequence > cachedM0Seq). Folding m[0] on every historian publish would bust
    // the prompt-cache prefix on a routine background publish — the exact bug the
    // m[0]/m[1] split exists to prevent. They fold into m[0] only on a HARD bust.
    //
    // NOTE: no memory row or mutation-log head is a trigger, and this decision
    // does not read them (memoryWatermarks: false above). A busting SOFT renders no
    // memory rows: other writers' inserts and edits reach the prompt at the next
    // HARD fold, and this session's own agent edits ride m[1] as fragments.
    // max_mutation_id (structural compartment delete/merge/recomp) IS a trigger
    // because it changes the rendered m[0] baseline content.
    //
    // NOTE: projectDocsHash is deliberately NOT a trigger. Project docs are part
    // of m[0], but docs-only edits must not evict the cached prefix; materializeM0
    // reads fresh docs whenever a natural HARD fold happens and stores that hash
    // with the bytes it actually rendered.
    if (args.state.cachedM0MaxMutationId !== current.maxMutationId) {
        return withToolSetHashComparison({ value: true, reason: "max_mutation_id" });
    }
    if (cachedUpgradeIdentity.upgradeState !== current.upgradeState) {
        return withToolSetHashComparison({ value: true, reason: "upgrade_state" });
    }
    return withToolSetHashComparison({ value: false, reason: null });
}

export interface TrimMemoriesResultV2 {
    selected: Memory[];
    renderOrder: Memory[];
}

export function trimMemoriesToBudgetV2(
    sessionId: string,
    memories: Memory[],
    budgetTokens: number,
    renderOptions: MemoryRenderOptions = {},
): TrimMemoriesResultV2 {
    const selectionOrder = [...memories].sort(compareMemorySelectionPriority);
    const selected: Memory[] = [];
    const accounting = createMemoryBlockAccounting(renderOptions);

    for (const memory of selectionOrder) {
        const cost = accounting.candidateCost(memory);
        if (accounting.usedTokens + cost > budgetTokens) continue;
        accounting.admit(memory, cost);
        selected.push(memory);
    }

    if (selected.length < memories.length) {
        sessionLog(
            sessionId,
            `v2 trimmed memories from ${memories.length} to ${selected.length} to fit injection budget of ${budgetTokens} tokens`,
        );
    }

    const renderOrder = [...selected].sort(memoryRenderOrder);

    return { selected, renderOrder };
}

export function trimWorkspaceMemoriesToBudgetV2(
    sessionId: string,
    memories: Memory[],
    budgetTokens: number,
    workspace: WorkspaceRenderContext,
    renderOptions: MemoryRenderOptions = {},
): TrimMemoriesResultV2 {
    if (!workspace.isWorkspaced) {
        return trimMemoriesToBudgetV2(sessionId, memories, budgetTokens, renderOptions);
    }

    const selected: Memory[] = [];
    const selectedIds = new Set<number>();
    const accounting = createMemoryBlockAccounting(renderOptions);
    const trySelect = (memory: Memory): boolean => {
        if (selectedIds.has(memory.id)) return false;
        const cost = accounting.candidateCost(memory);
        if (accounting.usedTokens + cost > budgetTokens) return false;
        selected.push(memory);
        selectedIds.add(memory.id);
        accounting.admit(memory, cost);
        return true;
    };

    for (const memory of memories
        .filter((candidate) => candidate.status === "permanent")
        .sort(compareMemorySelectionPriority)) {
        trySelect(memory);
    }

    const remainingAfterPermanent = Math.max(0, budgetTokens - accounting.usedTokens);
    const floorTokens = remainingAfterPermanent / Math.max(1, workspace.identities.length);
    const byIdentity = new Map<string, Memory[]>();
    for (const memory of memories) {
        if (memory.status === "permanent") continue;
        const identity = memoryCanonicalIdentity(memory, workspace);
        if (!identity) continue;
        const list = byIdentity.get(identity) ?? [];
        list.push(memory);
        byIdentity.set(identity, list);
    }

    for (const identity of workspace.identities) {
        let memberTokens = 0;
        const candidates = (byIdentity.get(identity) ?? []).sort(compareMemorySelectionPriority);
        for (const memory of candidates) {
            if (selectedIds.has(memory.id)) continue;
            const cost = accounting.candidateCost(memory);
            if (memberTokens + cost > floorTokens) continue;
            if (accounting.usedTokens + cost > budgetTokens) continue;
            selected.push(memory);
            selectedIds.add(memory.id);
            accounting.admit(memory, cost);
            memberTokens += cost;
        }
    }

    const remaining = memories
        .filter((memory) => !selectedIds.has(memory.id))
        .sort(compareMemorySelectionPriority);
    for (const memory of remaining) {
        trySelect(memory);
    }

    if (selected.length < memories.length) {
        sessionLog(
            sessionId,
            `v2 trimmed memories from ${memories.length} to ${selected.length} to fit injection budget of ${budgetTokens} tokens`,
        );
    }

    return { selected, renderOrder: [...selected].sort(memoryRenderOrder) };
}

function safeGetActiveUserMemories(db: Database): UserMemory[] {
    try {
        return getActiveUserMemories(db);
    } catch (error) {
        if (String(error).includes("no such table: user_memories")) return [];
        throw error;
    }
}

export function trimUserMemoriesToBudget(
    memories: UserMemory[],
    budgetTokens: number,
): UserMemory[] {
    const selected: UserMemory[] = [];
    let usedTokens = 0;
    for (const memory of memories) {
        const tokens = estimateTokens(`- ${memory.content}`) + 4;
        if (usedTokens + tokens > budgetTokens) continue;
        selected.push(memory);
        usedTokens += tokens;
    }
    return selected;
}

function readM0Compartments(db: Database, sessionId: string): M0Compartment[] {
    const rows = cachedStatement(
        m0CompartmentStatements,
        db,
        `SELECT id, session_id, sequence, start_message, end_message, start_message_id,
                end_message_id, start_block_index, end_block_index, title, content, p1, p2, p3, p4, episode_type,
                created_at, importance, legacy, rebase_status
           FROM compartments
          WHERE session_id = ?
          ORDER BY sequence ASC`,
    ).all(sessionId) as Array<Record<string, unknown>>;

    return rows.map(rowToM0Compartment);
}

function nullableString(value: unknown): string | null {
    return typeof value === "string" ? value : null;
}

/**
 * Resolve every boundary in one OpenCode DB query for a fresh m[0] or m[1] render.
 * Callers invoke this only on existing materialize/refresh paths; defer passes replay
 * persisted bytes without consulting live timestamps.
 */
function withCompartmentDates(
    db: Database,
    sessionId: string,
    compartments: M0Compartment[],
    temporalAwareness: boolean | undefined,
): M0Compartment[] {
    if (!temporalAwareness || compartments.length === 0) return compartments;

    const ordinals = new Set<number>();
    for (const compartment of compartments) {
        ordinals.add(compartment.startMessage);
        ordinals.add(compartment.endMessage);
    }
    // Do not let the non-null time predicate select the session/time index:
    // it would visit every timestamp in the session instead of these ordinals.
    const indexedRows = db
        .prepare(
            `SELECT message_ordinal AS ordinal, message_time_ms AS time
               FROM message_fts_rowid_map
              WHERE session_id = ?
                AND +message_time_ms IS NOT NULL
                AND message_ordinal IN (SELECT value FROM json_each(?))`,
        )
        .all(sessionId, JSON.stringify([...ordinals])) as Array<{ ordinal: number; time: number }>;
    const indexedTimes = new Map(indexedRows.map((row) => [row.ordinal, row.time]));
    const fallbackIds = new Set<string>();
    for (const compartment of compartments) {
        if (!indexedTimes.has(compartment.startMessage) && compartment.startMessageId) {
            fallbackIds.add(compartment.startMessageId);
        }
        if (!indexedTimes.has(compartment.endMessage) && compartment.endMessageId) {
            fallbackIds.add(compartment.endMessageId);
        }
    }
    const fallbackTimes =
        fallbackIds.size > 0
            ? getMessageTimesFromOpenCodeDb(sessionId, Array.from(fallbackIds))
            : new Map<string, number>();
    return compartments.map((compartment) => {
        const startMs =
            indexedTimes.get(compartment.startMessage) ??
            fallbackTimes.get(compartment.startMessageId);
        const endMs =
            indexedTimes.get(compartment.endMessage) ?? fallbackTimes.get(compartment.endMessageId);
        if (startMs === undefined || endMs === undefined) return compartment;
        return {
            ...compartment,
            startDate: formatDate(startMs),
            endDate: formatDate(endMs),
        };
    });
}

function rowToM0Compartment(row: Record<string, unknown>): M0Compartment {
    return {
        id: Number(row.id ?? 0),
        sessionId: String(row.session_id ?? ""),
        sequence: Number(row.sequence ?? 0),
        startMessage: Number(row.start_message ?? 0),
        endMessage: Number(row.end_message ?? 0),
        startMessageId: String(row.start_message_id ?? ""),
        endMessageId: String(row.end_message_id ?? ""),
        startBlockIndex: row.start_block_index == null ? undefined : Number(row.start_block_index),
        endBlockIndex: row.end_block_index == null ? undefined : Number(row.end_block_index),
        title: String(row.title ?? ""),
        content: String(row.content ?? ""),
        p1: nullableString(row.p1),
        p2: nullableString(row.p2),
        p3: nullableString(row.p3),
        p4: nullableString(row.p4),
        importance: Number(row.importance ?? 50),
        episodeType: nullableString(row.episode_type),
        legacy: Number(row.legacy ?? 0),
        createdAt: Number(row.created_at ?? 0),
        rebaseStatus: row.rebase_status === "unresolved" ? "unresolved" : "ok",
    };
}

function readNewCompartments(
    db: Database,
    sessionId: string,
    afterSequence: number,
): M0Compartment[] {
    const rows = cachedStatement(
        newCompartmentStatements,
        db,
        `SELECT id, session_id, sequence, start_message, end_message, start_message_id,
                end_message_id, start_block_index, end_block_index, title, content, p1, p2, p3, p4, episode_type,
                created_at, importance, legacy, rebase_status
           FROM compartments
          WHERE session_id = ? AND sequence > ?
          ORDER BY sequence ASC`,
    ).all(sessionId, afterSequence) as Array<Record<string, unknown>>;
    return rows.map(rowToM0Compartment);
}

/**
 * Incremental token accounting for the grouped memory block. Trimming probes
 * hundreds of candidates against the budget; re-rendering and re-tokenizing the
 * whole block per probe is O(n²) in tokenizer passes (~250ms at a 260-memory
 * pool — a hot-path stall on materialize and the sidebar RPC). Instead: measure
 * the wrapper once, each candidate line once, and each category's open/close
 * tags once when that category first appears. BPE merges across the newline
 * joins can only shrink the whole relative to the sum of its parts, so this
 * additive account is a slight UPPER bound on the rendered block — trims stay
 * conservative and the injected block can only land under the budget, never
 * over it.
 */
function createMemoryBlockAccounting(renderOptions: MemoryRenderOptions) {
    const seenCategories = new Set<string>();
    const categoryCost = new Map<string, number>();
    return {
        usedTokens: estimateTokens("<project-memory>\n</project-memory>"),
        candidateCost(memory: Memory): number {
            const line = renderMemoryLineV2(
                memory,
                renderOptions.sourceNameByMemoryId?.get(memory.id),
            );
            let cost = estimateTokens(`${line}\n`);
            if (!seenCategories.has(memory.category)) {
                let tags = categoryCost.get(memory.category);
                if (tags === undefined) {
                    tags = estimateTokens(
                        `<${escapeXmlAttr(memory.category)}>\n</${escapeXmlAttr(memory.category)}>\n`,
                    );
                    categoryCost.set(memory.category, tags);
                }
                cost += tags;
            }
            return cost;
        },
        admit(memory: Memory, cost: number): void {
            this.usedTokens += cost;
            seenCategories.add(memory.category);
        },
    };
}

/** Render one compact memory fact line. Importance still controls selection, but
 * is deliberately absent from the wire so classification-only updates do not change bytes. */
export function renderMemoryLineV2(memory: Memory, sourceName?: string): string {
    const source = sourceName ? ` [${escapeXmlContent(sourceName)}]` : "";
    return `#${memory.id}${source}: ${escapeXmlContent(memory.content)}`;
}

export function renderMemoryBlockV2(
    memories: Memory[],
    wrapper = "project-memory",
    renderOptions: MemoryRenderOptions = {},
): string {
    if (memories.length === 0) return "";
    const ordered = [...memories].sort(memoryRenderOrder);
    const lines = [`<${wrapper}>`];
    let openCategory: string | undefined;
    for (const memory of ordered) {
        if (memory.category !== openCategory) {
            if (openCategory !== undefined) lines.push(`</${escapeXmlAttr(openCategory)}>`);
            openCategory = memory.category;
            lines.push(`<${escapeXmlAttr(openCategory)}>`);
        }
        lines.push(renderMemoryLineV2(memory, renderOptions.sourceNameByMemoryId?.get(memory.id)));
    }
    if (openCategory !== undefined) lines.push(`</${escapeXmlAttr(openCategory)}>`);
    lines.push(`</${wrapper}>`);
    return lines.join("\n");
}

function renderUserProfileBlock(memories: UserMemory[], wrapper = "user-profile"): string {
    if (memories.length === 0) return "";
    const lines = [`<${wrapper}>`];
    for (const memory of memories) {
        lines.push(`- ${escapeXmlContent(renderUserProfileContent(memory.content))}`);
    }
    lines.push(`</${wrapper}>`);
    return lines.join("\n");
}

/**
 * v2 decayed session-history rendering delegates entirely to the shared
 * `decay-render` module (which uses the validated `decay-curve` formula). This
 * keeps OpenCode and Pi byte-identical and ensures the council-validated decay
 * math is the single source of truth — no local approximation lives here.
 *
 * Facts are NOT a render input (v2 faithful: facts = promoted memories).
 */
function renderSessionHistoryWithDecay(args: {
    compartments: M0Compartment[];
    historyBudgetTokens: number;
}): string {
    return renderDecayedCompartments({
        compartments: args.compartments,
        historyBudgetTokens: args.historyBudgetTokens,
    });
}

/** Remove a stale mural reference when a legacy cached baseline has no paired image payload. */
export function stripMemoryMuralBlock(m0Text: string): string {
    return m0Text
        .split("\n\n")
        .filter(
            (section) =>
                !(section.startsWith("<memory-mural>\n") && section.endsWith("\n</memory-mural>")),
        )
        .join("\n\n")
        .trim();
}

/**
 * The m[0]/m[1] texts the injection serves from a saved pair, as they go out on
 * the wire: a saved m[0] that names a mural it has no stored image for is served
 * without that block (see the replay in injectM0M1). Null for a part that is
 * not saved.
 */
export function servedHeadTexts(
    state: Pick<M0M1State, "cachedM0Bytes" | "cachedM1Bytes" | "cachedM0MuralDataUrl">,
): { m0Text: string | null; m1Text: string | null } {
    const m0Text = decodeM0Bytes(state.cachedM0Bytes);
    return {
        m0Text:
            m0Text !== null && !state.cachedM0MuralDataUrl ? stripMemoryMuralBlock(m0Text) : m0Text,
        m1Text: decodeM0Bytes(state.cachedM1Bytes),
    };
}

export function renderM0(args: {
    projectDocs: string;
    userProfileBaseline: UserMemory[];
    compartments: M0Compartment[];
    memories: Memory[];
    facts: SessionFact[];
    mural?: { enabled: boolean; supportsVision: boolean; dataUrl?: string };
    memoryRenderOptions?: MemoryRenderOptions;
    historyBudgetTokens?: number;
    userProfileBudgetTokens?: number;
    decayPressureMultiplier?: number;
    modelKey?: string;
}): string {
    const sections: string[] = [];
    if (args.projectDocs.length > 0) sections.push(args.projectDocs);
    const userProfile = renderUserProfileBlock(
        trimUserMemoriesToBudget(
            args.userProfileBaseline,
            args.userProfileBudgetTokens ?? DEFAULT_USER_PROFILE_BUDGET_TOKENS,
        ),
    );
    if (userProfile) sections.push(userProfile);

    // The +15% drift "pressure multiplier" maps to a proportionally tighter
    // effective budget (lower budget → higher curve pressure → more demotion),
    // keeping decay-curve.ts the single source of pressure math.
    const baseBudget = historyLocalBudget(
        args.historyBudgetTokens ?? DEFAULT_HISTORY_BUDGET_TOKENS,
        args.modelKey,
    );
    const effectiveBudget = baseBudget / Math.max(1, args.decayPressureMultiplier ?? 1);
    const sessionHistory = renderSessionHistoryWithDecay({
        compartments: args.compartments,
        historyBudgetTokens: effectiveBudget,
    });
    sections.push(
        sessionHistory.length > 0
            ? `<session-history>\n${sessionHistory}\n</session-history>`
            : M0_EMPTY_BODY,
    );

    const memoriesBlock = renderMemoryBlockV2(
        args.memories,
        "project-memory",
        args.memoryRenderOptions,
    );
    if (memoriesBlock) sections.push(memoriesBlock);
    if (args.mural?.enabled && args.mural.supportsVision && args.mural.dataUrl) {
        sections.push(MEMORY_MURAL_BLOCK);
    }
    return sections.join("\n\n").trim();
}

function applyMarkersToState(
    state: M0M1State,
    m0Bytes: Buffer,
    markers: M0SnapshotMarkers,
    m1Bytes: Buffer,
    renderedM0Ids: readonly number[],
): void {
    state.cachedM0Bytes = m0Bytes;
    if (m1Bytes) state.cachedM1Bytes = m1Bytes;
    state.cachedM0ProjectMemoryEpoch = markers.projectMemoryEpoch;
    state.cachedM0WorkspaceFingerprint = markers.workspaceFingerprint;
    state.cachedM0ProjectUserProfileVersion = markers.projectUserProfileVersion;
    state.cachedM0MaxCompartmentSeq = markers.maxCompartmentSeq;
    state.cachedM0MaxMemoryId = markers.maxMemoryId;
    state.cachedM0MaxMutationId = markers.maxMutationId;
    state.cachedM0MaxMemoryMutationId = markers.maxMemoryMutationId;
    state.cachedM0ProjectDocsHash = markers.projectDocsHash;
    state.cachedM0MaterializedAt = markers.materializedAt;
    state.cachedM0ScoreSelectionWatermark = markers.scoreSelectionWatermark ?? 0;
    state.cachedM0SessionFactsVersion = markers.sessionFactsVersion;
    state.cachedM0UpgradeState = withCachedM0ToolDefinitionsHash(
        withCachedM0MemoryIds(
            encodeCachedM0UpgradeIdentity(
                markers.upgradeState,
                markers.compartmentRenderEpoch,
                markers.muralEnabled,
                markers.renderBudgetIdentity,
                markers.memoryRenderEpoch,
                markers.renderedBudgets ?? null,
            ),
            renderedM0Ids,
        ),
        markers.toolDefinitionsHash ?? null,
    );
    // Runtime markers must be mirrored into flat state because the next
    // mustMaterialize pass reads cachedM0SystemHash/ToolSetHash/ModelKey directly
    // rather than snapshotMarkers. Omitting them leaves a stale baseline until a
    // DB reload; for HARD triggers that would re-fire the same fold, while the
    // tool-set marker would lose its comparison baseline.
    state.cachedM0SystemHash = markers.systemHash;
    state.cachedM0ToolSetHash = markers.toolSetHash;
    state.cachedM0ModelKey = markers.modelKey;
    state.cachedM0ProjectIdentity = markers.projectIdentity;
    state.cachedM0MuralHash = markers.muralHash ?? null;
    state.snapshotMarkers = markers;
}

/**
 * Real-tokenizer size of ONLY the <session-history> slice of a rendered m[0].
 *
 * The over-budget tightening loop must compare the history block against the
 * history budget — NOT the whole m[0]. m[0] also carries <project-docs>,
 * <user-profile>, and <project-memory>, each with its own budget; charging
 * those fixed blocks against the history budget falsely inflates measured cost,
 * over-tightens decay pressure, and starves session-history (e.g. project-docs
 * ~20K eating into a 98K history budget collapsed the effective budget to ~73K,
 * archiving ~157 extra compartments). Returns 0 when no session-history slice is
 * present (empty-history placeholder), so the loop never fires on empty history.
 */
function historySliceTokens(m0Text: string): number {
    const slice = extractM0Block(m0Text, "session-history");
    return slice ? estimateTokens(slice) : 0;
}

/**
 * Resolve the mural wire options for a HARD fold: no image unless the mural
 * feature is enabled AND this fold's model accepts images. Renders the
 * deterministic mural on demand (cheap change-detection; PNG only on change).
 * Returns undefined when the feature is off so renderM0 skips the block cleanly.
 */
function resolveMuralForM0(
    options: M0M1RenderOptions,
    projectPath: string | undefined,
    modelKey: string,
    budgetTokens: number,
    mode: "persist" | "read-only" = "persist",
    capturedPool?: MuralPool,
): MuralWireOptions | undefined {
    if (options.memoryEnabled === false || !options.muralEnabled) return undefined;
    return resolveMuralWire(
        options.db,
        projectPath,
        modelKey,
        true,
        budgetTokens,
        mode,
        capturedPool,
        options.sessionId,
    );
}

/** Rows drawn as mural cues, taken from the fold's captured pool. */
function cueMemoriesFor(
    mural: MuralWireOptions | undefined,
    pools: ReadonlyArray<readonly Memory[] | undefined>,
): Memory[] {
    const ids = mural?.enabled && mural.supportsVision && mural.dataUrl ? mural.cueMemoryIds : [];
    if (!ids || ids.length === 0) return [];
    const byId = new Map<number, Memory>();
    for (const pool of pools) for (const memory of pool ?? []) byId.set(memory.id, memory);
    return ids.flatMap((id) => {
        const memory = byId.get(id);
        return memory ? [memory] : [];
    });
}

let foldSavepoints = 0;

/**
 * One of the fold's own transactions. On a connection with no transaction open
 * it runs the statements the caller passes (BEGIN or BEGIN IMMEDIATE, then
 * COMMIT or ROLLBACK), exactly as a fold always has. On a connection that
 * already has one open it uses a savepoint instead: SQLite refuses a nested
 * BEGIN, and a COMMIT would end the caller's transaction. The OpenCode 2
 * manual-compaction staging renders a fold inside its own write transaction and
 * rolls it back; no other caller nests. The savepoint name is unique, so a
 * second rollback after the first (both catch blocks below can run) fails on a
 * missing savepoint instead of rolling back an enclosing one.
 */
function foldTransaction(db: Database, begin: () => void, takesWriter: boolean) {
    const savepoint = isSqliteTransactionOpen(db) ? `mc_fold_${++foldSavepoints}` : null;
    if (savepoint) {
        db.exec(`SAVEPOINT ${savepoint}`);
        // A write section must hold the write lock when it starts, as BEGIN
        // IMMEDIATE guarantees on the ordinary path. The caller's transaction
        // may not have written yet; SQLite takes the lock at the first write
        // statement, even one that changes no row.
        if (takesWriter) db.exec("UPDATE session_meta SET session_id = session_id WHERE 0");
    } else begin();
    return {
        commit(commit: () => void): void {
            if (savepoint) db.exec(`RELEASE ${savepoint}`);
            else commit();
        },
        rollback(rollback: () => void): void {
            if (!savepoint) {
                rollback();
                return;
            }
            db.exec(`ROLLBACK TO ${savepoint}`);
            db.exec(`RELEASE ${savepoint}`);
        },
    };
}

/** The fold's input snapshot (`begin` runs BEGIN when no transaction is open). */
function beginFoldRead(db: Database, begin: () => void) {
    return foldTransaction(db, begin, false);
}

/**
 * The fold's write section (`begin` runs BEGIN IMMEDIATE when no transaction is
 * open). It returns holding the write lock on both paths, so the caller's
 * measurement of how long the lock is held (for the slow-write log) starts
 * once the lock is taken and never includes waiting for it.
 */
function beginFoldWriter(db: Database, begin: () => void) {
    return foldTransaction(db, begin, true);
}

/** A baseline rendered by `materializeM0` with `{ persist: false }`: nothing was stored. */
export interface RenderedM0Head {
    m0Bytes: Buffer;
    m0Text: string;
    snapshotMarkers: M0SnapshotMarkers;
    renderedMemoryIds: number[];
}

export function materializeM0(options: M0M1RenderOptions): MaterializeM0Result;
/**
 * Render the baseline exactly as a fold would, but keep nothing: no cached pair
 * or markers, no memory manifest, no baseline boundary, no mural manifest, and
 * no change to `options.state`. Only the reads a fold makes happen. For a caller
 * that must answer with the head a fold would produce while no fold is due.
 */
export function materializeM0(
    options: M0M1RenderOptions,
    render: { persist: false },
): RenderedM0Head;
export function materializeM0(
    options: M0M1RenderOptions,
    render?: { persist: false },
): MaterializeM0Result | RenderedM0Head {
    const persist = render?.persist !== false;
    const projectPath = options.projectPath;
    const projectDirectory = options.projectDirectory ?? projectPath ?? "";
    let snapshotMarkers: M0SnapshotMarkers;
    let compartments: M0Compartment[] = [];
    let facts: SessionFact[] = [];
    let memories: Memory[] = [];
    let userMemories: UserMemory[] = [];
    let muralPool: MuralPool | undefined;
    let foldRevisions = new Map<number, number>();
    let foldFragmentWatermark = 0;
    let workspace = resolveWorkspaceRenderContext({
        db: options.db,
        projectPath,
        workspaceIdentitySet: options.workspaceIdentitySet,
    });
    let docs: { renderedBlock: string; canonicalHash: string } = {
        renderedBlock: "",
        canonicalHash: "",
    };

    // One timestamp for the whole HARD fold: memory expiry cutoff at read time must
    // match persisted materializedAt (defer replays that value). Live Date.now() at
    // read vs a later Date.now() at persist created a determinism gap inside the fold.
    const foldMaterializedAt = Date.now();

    const inputs = beginFoldRead(options.db, () => options.db.exec("BEGIN"));
    try {
        workspace = resolveWorkspaceRenderContext({
            db: options.db,
            projectPath,
            workspaceIdentitySet: options.workspaceIdentitySet,
        });
        snapshotMarkers = readCurrentM0SnapshotMarkers({
            db: options.db,
            sessionId: options.sessionId,
            projectPath,
            projectDirectory,
            injectDocs: options.injectDocs,
            memoryEnabled: options.memoryEnabled,
            muralEnabled: options.muralEnabled,
            memoryInjectionBudgetTokens: options.memoryInjectionBudgetTokens,
            historyBudgetTokens: options.historyBudgetTokens,
            historyBudgetPolicyIdentity: options.historyBudgetPolicyIdentity,
            hardSignals: options.hardSignals,
            workspaceIdentitySet: {
                identities: workspace.identities,
                namesByIdentity: workspace.namesByIdentity,
            },
        });
        docs = readProjectDocsForM0(projectDirectory, options.injectDocs);
        snapshotMarkers.projectDocsHash = docs.canonicalHash;
        // Compaction-off: the zero-compartment path — historical compartment
        // rows exist but never render into <session-history>. The snapshot
        // markers still read the real maxCompartmentSeq so the staleness
        // check stays accurate; only the render input is emptied.
        const projected = projectCompartmentScores(
            options.db,
            options.sessionId,
            options.compactionOff ? [] : readM0Compartments(options.db, options.sessionId),
            "latest",
        );
        compartments = projected.compartments;
        snapshotMarkers.scoreSelectionWatermark = projected.watermark;
        // v2 faithful facts: session_facts is retired as a render source (facts
        // promote to project memory, rendered below via `memories`). Keep `facts`
        // empty so renderSessionHistoryWithDecay never emits a <session_facts>
        // block and no stale pre-v2 rows leak into m[0].
        facts = [];
        memories = projectPath
            ? readM0ProjectMemories(options.db, projectPath, workspace, foldMaterializedAt)
            : [];
        userMemories = options.memoryEnabled === false ? [] : safeGetActiveUserMemories(options.db);
        // Capture revisions and the mural's rows/cues in this same read snapshot,
        // so the text, the image and their manifest describe one memory state.
        if (
            projectPath &&
            options.memoryEnabled !== false &&
            options.muralEnabled &&
            !options.mural
        )
            muralPool = readMuralPool(options.db, projectPath);
        foldRevisions = readMemoryRevisions(options.db, [
            ...memories.map((memory) => memory.id),
            ...(muralPool?.memories ?? []).map((memory) => memory.id),
        ]);
        // Every agent fragment up to here is already in the rows this snapshot read.
        foldFragmentWatermark = maxAgentFragmentId(options.db, options.sessionId);
        inputs.commit(() => options.db.exec("COMMIT"));
    } catch (error) {
        try {
            inputs.rollback(() => options.db.exec("ROLLBACK"));
        } catch {
            // ignore rollback failures from an already-closed transaction
        }
        throw error;
    }
    options.afterM0InputsReadForTest?.();

    compartments = withCompartmentDates(
        options.db,
        options.sessionId,
        compartments,
        options.temporalAwareness,
    );

    const memoryBudget = options.memoryInjectionBudgetTokens ?? DEFAULT_MEMORY_BUDGET_TOKENS;
    const memoryRenderOptions: MemoryRenderOptions = {
        sourceNameByMemoryId: sourceNamesForMemories({
            memories,
            projectPath,
            workspace,
        }),
    };
    const trimmed = workspace.isWorkspaced
        ? trimWorkspaceMemoriesToBudgetV2(
              options.sessionId,
              memories,
              memoryBudget,
              workspace,
              memoryRenderOptions,
          )
        : trimMemoriesToBudgetV2(options.sessionId, memories, memoryBudget);
    // On-demand mural: an explicit test-supplied `mural` wins; otherwise resolve
    // it from the feature flag + this fold's model key. Runs INSIDE the HARD fold
    // (not on defers), so the injected image only swaps on a natural fold — the
    // baked-in cachedM0MuralDataUrl replays on defer passes.
    const mural =
        options.memoryEnabled === false
            ? undefined
            : (options.mural ??
              resolveMuralForM0(
                  options,
                  projectPath,
                  snapshotMarkers.modelKey,
                  memoryBudget,
                  persist ? "persist" : "read-only",
                  muralPool,
              ));
    let decayPressureMultiplier = 1;
    let m0Text = renderM0({
        projectDocs: docs.renderedBlock,
        userProfileBaseline: userMemories,
        compartments,
        memories: trimmed.renderOrder,
        facts,
        memoryRenderOptions,
        historyBudgetTokens: options.historyBudgetTokens ?? DEFAULT_HISTORY_BUDGET_TOKENS,
        modelKey: snapshotMarkers.modelKey,
        userProfileBudgetTokens: options.userProfileBudgetTokens,
        decayPressureMultiplier,
        mural,
    });

    let attempts = 0;
    const budget = historyLocalBudget(
        options.historyBudgetTokens ?? DEFAULT_HISTORY_BUDGET_TOKENS,
        snapshotMarkers.modelKey,
    );
    while (budget > 0 && historySliceTokens(m0Text) > budget * 1.05 && attempts < 3) {
        decayPressureMultiplier *= 1.15;
        m0Text = renderM0({
            projectDocs: docs.renderedBlock,
            userProfileBaseline: userMemories,
            compartments,
            memories: trimmed.renderOrder,
            facts,
            memoryRenderOptions,
            historyBudgetTokens: budget,
            userProfileBudgetTokens: options.userProfileBudgetTokens,
            decayPressureMultiplier,
            mural,
        });
        attempts += 1;
    }

    if (m0Text.length === 0) m0Text = M0_EMPTY_BODY;
    const m0Bytes = Buffer.from(m0Text, "utf8");
    const frozenMuralDataUrl =
        mural?.enabled && mural.supportsVision ? (mural.dataUrl ?? null) : null;
    const frozenMuralHash =
        mural?.enabled && mural.supportsVision ? (mural.contentHash ?? null) : null;
    snapshotMarkers.muralHash = frozenMuralHash;
    snapshotMarkers.materializedAt = foldMaterializedAt;
    const renderedMemoryIds = trimmed.renderOrder.map((m) => m.id);
    // Everything above only reads; everything below writes.
    if (!persist) return { m0Bytes, m0Text, snapshotMarkers, renderedMemoryIds };
    options.beforePhase3ForTest?.();

    const steps = new WriteTransactionSteps();
    const upgradeIdentity = withCachedM0ToolDefinitionsHash(
        withCachedM0MemoryIds(
            encodeCachedM0UpgradeIdentity(
                snapshotMarkers.upgradeState,
                snapshotMarkers.compartmentRenderEpoch,
                snapshotMarkers.muralEnabled,
                snapshotMarkers.renderBudgetIdentity,
                snapshotMarkers.memoryRenderEpoch,
                snapshotMarkers.renderedBudgets ?? null,
            ),
            renderedMemoryIds,
        ),
        snapshotMarkers.toolDefinitionsHash ?? null,
    );
    const baselineEndMessageId = lastCompartmentBoundaryId(compartments);
    const baselineEndPartial = compartments.some(
        (row) => row.endMessageId === baselineEndMessageId && row.endBlockIndex != null,
    );
    steps.mark("pre_metadata");
    const commitFold = options.onFoldPrepare?.();
    steps.mark("pre_onFoldPrepare");
    let m1Text = M1_EMPTY_PLACEHOLDER;
    let m1Bytes = Buffer.from(m1Text, "utf8");
    options.beforeCacheCommitForTest?.();
    const writer = beginFoldWriter(options.db, () => options.db.exec("BEGIN IMMEDIATE"));
    const transactionStartedAt = performance.now();
    steps.reset();
    try {
        // The head this write replaces: a changed head raises the saved-change
        // counter in this same transaction (raiseForHeadWrite).
        const headBefore = readStoredHead(options.db, options.sessionId);
        const currentWorkspace = resolveWorkspaceRenderContext({
            db: options.db,
            projectPath,
            workspaceIdentitySet: options.workspaceIdentitySet,
        });
        const current: M0SnapshotMarkers = {
            projectMemoryEpoch: getProjectMemoryEpoch(options.db, projectPath),
            workspaceFingerprint: currentWorkspace.isWorkspaced
                ? computeWorkspaceEpochFingerprint(options.db, currentWorkspace.identities)
                : null,
            projectUserProfileVersion: getGlobalUserProfileVersion(options.db),
            maxCompartmentSeq: getMaxCompartmentSeq(options.db, options.sessionId),
            maxMemoryId: currentWorkspace.isWorkspaced
                ? getMaxMemoryIdForProjects(
                      options.db,
                      currentWorkspace.expandedIdentities,
                      currentWorkspace.ownIdentities,
                      currentWorkspace.shareCategories,
                      foldMaterializedAt,
                  )
                : getMaxMemoryId(options.db, projectPath, foldMaterializedAt),
            maxMutationId: getMaxM0MutationId(options.db, options.sessionId) ?? 0,
            maxMemoryMutationId: currentWorkspace.isWorkspaced
                ? (getMaxMemoryMutationIdForProjects(
                      options.db,
                      currentWorkspace.expandedIdentities,
                  ) ?? 0)
                : projectPath
                  ? (getMaxMemoryMutationId(options.db, projectPath) ?? 0)
                  : 0,
            projectDocsHash: snapshotMarkers.projectDocsHash,
            materializedAt: foldMaterializedAt,
            sessionFactsVersion: getSessionFactsVersion(options.db, options.sessionId),
            upgradeState: getUpgradeState(options.db, options.sessionId),
            compartmentRenderEpoch: COMPARTMENT_RENDER_EPOCH,
            memoryRenderEpoch: MEMORY_RENDER_FORMAT_EPOCH,
            // HARD-bust markers are flight-constant (system/tool/model identity of
            // THIS request) — they cannot change mid-materialization-transaction,
            // so carry the captured values and exclude them from the stale check.
            systemHash: snapshotMarkers.systemHash,
            toolSetHash: snapshotMarkers.toolSetHash,
            toolDefinitionsHash: snapshotMarkers.toolDefinitionsHash,
            modelKey: snapshotMarkers.modelKey,
            projectIdentity: projectPath ?? null,
            muralEnabled: snapshotMarkers.muralEnabled,
            renderBudgetIdentity: snapshotMarkers.renderBudgetIdentity,
            renderedBudgets: snapshotMarkers.renderedBudgets,
        };
        // NOTE: maxMemoryId is deliberately EXCLUDED from this stale-check.
        // A memory inserted after this fold's read is not lost: this fold's own
        // m[1], rendered under the writer below, admits rows above the fold's
        // maxMemoryId. The memory mutation cursor IS included: a log row written
        // after the read would make this fold's m[0] stale, so the fold retries.
        const memoryEpochStale =
            current.workspaceFingerprint !== null || snapshotMarkers.workspaceFingerprint !== null
                ? current.workspaceFingerprint !== snapshotMarkers.workspaceFingerprint
                : current.projectMemoryEpoch !== snapshotMarkers.projectMemoryEpoch;
        const stale =
            memoryEpochStale ||
            current.projectUserProfileVersion !== snapshotMarkers.projectUserProfileVersion ||
            current.maxCompartmentSeq !== snapshotMarkers.maxCompartmentSeq ||
            current.maxMutationId !== snapshotMarkers.maxMutationId ||
            current.maxMemoryMutationId !== snapshotMarkers.maxMemoryMutationId ||
            current.sessionFactsVersion !== snapshotMarkers.sessionFactsVersion ||
            current.upgradeState !== snapshotMarkers.upgradeState ||
            (current.projectIdentity ?? null) !== (snapshotMarkers.projectIdentity ?? null);
        if (stale) {
            writer.rollback(() => options.db.exec("ROLLBACK"));
            throw new MaterializeContentionError({ reason: "snapshot changed before Phase 3" });
        }

        steps.mark("staleCheck");
        // Keep all delta reads under the writer: selection timestamps, in-place
        // compartment rewrites and indexed dates are not covered by m[0]'s CAS.
        const rendered = renderM1WithMetadata(
            {
                ...options,
                workspaceIdentitySet: {
                    identities: workspace.identities,
                    namesByIdentity: workspace.namesByIdentity,
                },
            },
            snapshotMarkers,
            renderedMemoryIds,
        );
        m1Text = rendered.text;
        m1Bytes = Buffer.from(m1Text, "utf8");
        const visibleMemoryIds = [
            ...new Set([...renderedMemoryIds, ...rendered.renderedMemoryIds]),
        ];
        const visibleIdsJson = JSON.stringify(visibleMemoryIds);
        steps.mark("m1Render");
        persistCachedM0(options.db, options.sessionId, {
            m0Bytes,
            muralDataUrl: frozenMuralDataUrl,
            muralHash: frozenMuralHash,
            projectMemoryEpoch: snapshotMarkers.projectMemoryEpoch,
            workspaceFingerprint: snapshotMarkers.workspaceFingerprint,
            projectUserProfileVersion: snapshotMarkers.projectUserProfileVersion,
            maxCompartmentSeq: snapshotMarkers.maxCompartmentSeq,
            maxMemoryId: snapshotMarkers.maxMemoryId,
            maxMutationId: snapshotMarkers.maxMutationId,
            maxMemoryMutationId: snapshotMarkers.maxMemoryMutationId,
            m1Bytes,
            projectDocsHash: snapshotMarkers.projectDocsHash,
            materializedAt: snapshotMarkers.materializedAt,
            sessionFactsVersion: snapshotMarkers.sessionFactsVersion,
            upgradeState: upgradeIdentity,
            systemHash: snapshotMarkers.systemHash,
            toolSetHash: snapshotMarkers.toolSetHash,
            modelKey: snapshotMarkers.modelKey,
            projectIdentity: snapshotMarkers.projectIdentity,
        });

        writeHardProjection(options.db, {
            sessionId: options.sessionId,
            projectPath,
            m0Text: m0Bytes.toString("utf8"),
            hardMemoryBlock: serializeHardMemoryBlock(
                rendered.hardMemory ?? { updateLines: [], newMemories: "" },
            ),
            fragmentWatermark: foldFragmentWatermark,
            revisions: new Map([
                ...foldRevisions,
                // Delta rows are read under this writer, so their revisions are too.
                ...readMemoryRevisions(
                    options.db,
                    (rendered.deltaMemories ?? []).map((memory) => memory.id),
                ),
            ]),
            textMemories: trimmed.renderOrder,
            cueMemories: cueMemoriesFor(mural, [muralPool?.memories, memories]),
            deltaMemories: rendered.deltaMemories ?? [],
        });
        steps.mark("persistCachedM0");
        // v2 path persists the rendered-memory identity itself. `memory_block_ids`
        // / `memory_block_count` are otherwise written ONLY by the dead legacy v1
        // render path, so without this they stay frozen at whatever the last legacy
        // render wrote — wrong sidebar "Injected" count AND a stale ctx_search
        // hide-already-visible filter after any memory change (e.g. the migration
        // delete+reinserts memories with NEW ids; the old ids linger here).
        // dogfood 2026-05-30: AFT showed "Injected 256" against 124 live memories,
        // all 256 ids deleted. Same transaction as the m[0] snapshot so the cached
        // bytes and their id manifest never diverge.
        writeSessionMetaCollection(
            options.db,
            options.sessionId,
            "memory_block_ids",
            visibleIdsJson,
        );
        options.db
            .prepare(
                "UPDATE session_meta SET memory_block_count = ?, cached_m0_last_baseline_end_message_id = ?, cached_m0_score_selection_watermark = ? WHERE session_id = ?",
            )
            .run(
                visibleMemoryIds.length,
                baselineEndMessageId,
                snapshotMarkers.scoreSelectionWatermark ?? 0,
                options.sessionId,
            );

        // Persist the boundary the freshly-rendered m[0]+m[1] cover (the latest
        // compartment's end message id). A cold post-restart pass reads this to
        // trim the live tail to what the cached summary covers — never past it —
        // so a compartment published after this materialize keeps its raw
        // messages in the tail until an exec pass folds it into m[1]. Same
        // transaction as the m[0] snapshot so bytes and boundary never diverge.
        steps.mark("sessionMeta");
        commitFold?.(options.db, { m0Bytes, m1Bytes, muralDataUrl: frozenMuralDataUrl });

        steps.mark("onFoldCommit");
        raiseForHeadWrite(options.db, options.sessionId, headBefore);
        writer.commit(() => options.db.exec("COMMIT"));
        options.state.memoryBlockCount = visibleMemoryIds.length;
        steps.mark("commit");
        logSlowWriteTransaction(
            "opencode_materialize_cache",
            transactionStartedAt,
            undefined,
            performance.now(),
            steps.durations,
        );
        options.state.cachedM0MuralDataUrl = frozenMuralDataUrl;
        options.state.cachedM0MuralHash = frozenMuralHash;
        options.state.cachedM0TrimBoundaryId = baselineEndMessageId;
        options.state.cachedM0TrimBoundaryPartial = baselineEndPartial;
    } catch (error) {
        try {
            writer.rollback(() => options.db.exec("ROLLBACK"));
        } catch {
            // already rolled back
        }
        throw error;
    }

    return { m0Bytes, m0Text, m1Bytes, m1Text, snapshotMarkers, renderedMemoryIds };
}

export function materializeWithRetry(
    options: M0M1RenderOptions,
    maxRetries = 3,
): MaterializeM0Result {
    let lastError: MaterializeContentionError | null = null;
    for (let attempt = 0; attempt < maxRetries; attempt++) {
        try {
            return materializeM0(options);
        } catch (error) {
            if (!(error instanceof MaterializeContentionError)) throw error;
            lastError = error;
        }
    }
    throw new MaterializeContentionError({
        retries: maxRetries,
        reason: lastError?.reason ?? "m[0] materialization contention exhausted",
    });
}

function renderMemoryUpdatesBlock(args: {
    db: Database;
    projectPath?: string;
    workspace: WorkspaceRenderContext;
    afterId: number;
    renderedMemoryIds: readonly number[];
    eligibleMemoryIds: ReadonlySet<number>;
}): { block: string; count: number; forcedMemoryIds: number[] } {
    if (!args.projectPath) {
        return { block: "", count: 0, forcedMemoryIds: [] };
    }

    const baselineIds = new Set(args.renderedMemoryIds);
    const mutations = args.workspace.isWorkspaced
        ? getMemoryMutationsForRenderByProjects(
              args.db,
              args.workspace.expandedIdentities,
              args.afterId,
              args.renderedMemoryIds,
          )
        : getMemoryMutationsForRender(
              args.db,
              args.projectPath,
              args.afterId,
              args.renderedMemoryIds,
          );
    if (mutations.length === 0) return { block: "", count: 0, forcedMemoryIds: [] };

    const forcedIds = new Set<number>();
    const lines = ["These memories changed since the snapshot below — trust these:"];
    for (const mutation of mutations) {
        if (mutation.mutationType === "superseded") {
            const replacementId = mutation.supersededById;
            if (
                replacementId !== null &&
                !baselineIds.has(replacementId) &&
                args.eligibleMemoryIds.has(replacementId)
            ) {
                forcedIds.add(replacementId);
            }
            if (!baselineIds.has(mutation.targetMemoryId)) continue;
            if (replacementId !== null && args.eligibleMemoryIds.has(replacementId)) {
                lines.push(`  <superseded id="${mutation.targetMemoryId}" by="${replacementId}"/>`);
            } else {
                lines.push(`  <removed id="${mutation.targetMemoryId}"/>`);
            }
            continue;
        }

        if (!baselineIds.has(mutation.targetMemoryId)) {
            if (mutation.visibilityChanged && args.eligibleMemoryIds.has(mutation.targetMemoryId)) {
                forcedIds.add(mutation.targetMemoryId);
            }
            continue;
        }
        if (!args.eligibleMemoryIds.has(mutation.targetMemoryId)) {
            lines.push(`  <removed id="${mutation.targetMemoryId}"/>`);
            continue;
        }
        if (mutation.visibilityChanged && mutation.newContent === null) continue;
        if (mutation.mutationType === "update") {
            const categoryAttr =
                mutation.category && mutation.category !== MEMORY_VISIBILITY_MUTATION_CATEGORY
                    ? ` category="${escapeXmlAttr(mutation.category)}"`
                    : "";
            lines.push(
                `  <updated id="${mutation.targetMemoryId}"${categoryAttr}>${escapeXmlContent(mutation.newContent ?? "")}</updated>`,
            );
            continue;
        }
        lines.push(`  <removed id="${mutation.targetMemoryId}"/>`);
    }

    const forcedMemoryIds = [...forcedIds]
        .sort((left, right) => left - right)
        .slice(0, MAX_FORCED_MEMORIES_PER_DELTA);
    if (lines.length === 1) return { block: "", count: 0, forcedMemoryIds };
    return {
        block: `<memory-updates>\n${lines.join("\n")}\n</memory-updates>`,
        count: lines.length - 1,
        forcedMemoryIds,
    };
}

interface RenderM1Result {
    text: string;
    memoryUpdateCount: number;
    renderedMemoryIds: number[];
    /**
     * Tokens of this m[1] without its <memory-updates> block. The refold backstop
     * measures this surface, so memory corrections never authorize a HARD fold.
     */
    pressureTokens: number;
    /** The memory blocks a HARD fold rendered, which later SOFT passes replay. */
    hardMemory?: HardMemoryBlock;
    /** Rows the HARD fold admitted to <new-memories>. */
    deltaMemories?: Memory[];
    wrapupPublicationUnconfirmed?: boolean;
}

/** New compartments past the m[0] watermark, at full fidelity. */
function renderNewCompartmentsBlock(
    options: M0M1RenderOptions,
    markers: M0SnapshotMarkers,
): string {
    const newCompartments = withCompartmentDates(
        options.db,
        options.sessionId,
        readNewCompartments(options.db, options.sessionId, markers.maxCompartmentSeq).filter(
            (c) => !isNoContentCompartment(c),
        ),
        options.temporalAwareness,
    );
    return newCompartments.length > 0
        ? `<new-compartments>\n${newCompartments
              .map((compartment) => renderCompartmentAtTier(compartment, 1))
              .join("\n\n")}\n</new-compartments>`
        : "";
}

/** The current user profile, when its global version moved since the m[0] baseline. */
function renderNewUserProfileBlock(options: M0M1RenderOptions, markers: M0SnapshotMarkers): string {
    if (
        options.memoryEnabled === false ||
        getGlobalUserProfileVersion(options.db) === markers.projectUserProfileVersion
    )
        return "";
    return renderUserProfileBlock(
        trimUserMemoriesToBudget(
            safeGetActiveUserMemories(options.db),
            Math.max(
                1,
                Math.floor(
                    (options.userProfileBudgetTokens ?? DEFAULT_USER_PROFILE_BUDGET_TOKENS) * 0.25,
                ),
            ),
        ),
        "new-user-profile",
    );
}

/**
 * The m[1] of an authorized delta refresh (SOFT). Frozen memory blocks and
 * admitted corrections replay byte for byte. New corrections come only from
 * this session's agent fragments and dashboard-tagged mutation-log payloads;
 * automated writers and other agents still wait for a baseline rebuild (HARD).
 */
function renderSoftM1(
    options: M0M1RenderOptions,
    markers: M0SnapshotMarkers,
    projection: AppliedProjection,
    m0Text: string,
    renderedMemoryIds: readonly number[],
): { result: RenderM1Result; projection: AppliedProjection } {
    if (!markers || markers.maxCompartmentSeq === undefined) {
        throw new RenderM1InvalidMarkersError(options.sessionId);
    }
    const compartmentsBlock = renderNewCompartmentsBlock(options, markers);
    const profileBlock = renderNewUserProfileBlock(options, markers);
    const hard = parseHardMemoryBlock(projection.hardMemoryBlock);
    const assemble = (updatesBlock: string): string => {
        const blocks = [updatesBlock, compartmentsBlock, hard.newMemories, profileBlock].filter(
            (block) => block.length > 0,
        );
        return blocks.length === 0
            ? M1_EMPTY_PLACEHOLDER
            : `<session-history-since>\n${blocks.join("\n")}\n</session-history-since>`;
    };
    const independent = assemble("");
    const pressureTokens = independent === M1_EMPTY_PLACEHOLDER ? 0 : estimateTokens(independent);
    const memory =
        options.memoryEnabled === false
            ? {
                  // Memory off appends nothing new; what was already served stays.
                  block: renderMemoryUpdatesFromLines([
                      ...hard.updateLines,
                      ...projection.committed.flatMap((fragment) => fragment.lines),
                  ]),
                  projection,
              }
            : composeSoftMemoryUpdates({
                  db: options.db,
                  sessionId: options.sessionId,
                  projectPath: options.projectPath,
                  dashboardAfterId: markers.maxMemoryMutationId,
                  baselineMemoryIds: renderedMemoryIds,
                  maxMemoryId: markers.maxMemoryId,
                  projection,
                  memoryBudgetTokens:
                      options.memoryInjectionBudgetTokens ?? DEFAULT_MEMORY_BUDGET_TOKENS,
                  historyBudgetTokens: options.historyBudgetTokens ?? DEFAULT_HISTORY_BUDGET_TOKENS,
                  independentTokens: pressureTokens,
                  m0Tokens: () => estimateTokens(m0Text),
              });
    return {
        result: {
            text: assemble(memory.block),
            memoryUpdateCount: memoryUpdatesLines(memory.block).length,
            renderedMemoryIds: [],
            pressureTokens,
        },
        projection: memory.projection,
    };
}

function renderM1WithMetadata(
    options: M0M1RenderOptions,
    markers: M0SnapshotMarkers,
    renderedMemoryIds: readonly number[],
): RenderM1Result {
    if (!markers || markers.maxCompartmentSeq === undefined) {
        throw new RenderM1InvalidMarkersError(options.sessionId);
    }

    const blocks: string[] = [];
    const workspace = resolveWorkspaceRenderContext({
        db: options.db,
        projectPath: options.projectPath,
        workspaceIdentitySet: options.workspaceIdentitySet,
    });

    const eligibleMemories = options.projectPath
        ? workspace.isWorkspaced
            ? getMemoriesByProjects(
                  options.db,
                  workspace.expandedIdentities,
                  ["active", "permanent"],
                  markers.materializedAt,
                  workspace.ownIdentities,
                  workspace.shareCategories,
              )
            : getMemoriesByProject(
                  options.db,
                  options.projectPath,
                  ["active", "permanent"],
                  markers.materializedAt,
              )
        : [];
    const eligibleMemoryIds = new Set(eligibleMemories.map((memory) => memory.id));
    const memoryUpdates = renderMemoryUpdatesBlock({
        db: options.db,
        projectPath: options.projectPath,
        workspace,
        afterId: markers.maxMemoryMutationId,
        renderedMemoryIds,
        eligibleMemoryIds,
    });
    if (memoryUpdates.block) blocks.push(memoryUpdates.block);

    const compartmentsBlock = renderNewCompartmentsBlock(options, markers);
    if (compartmentsBlock) blocks.push(compartmentsBlock);

    const forcedMemoryIds = new Set(memoryUpdates.forcedMemoryIds);
    const newMemories = eligibleMemories.filter(
        (memory) => memory.id > markers.maxMemoryId && !forcedMemoryIds.has(memory.id),
    );
    const newMemoryRenderOptions: MemoryRenderOptions = {
        sourceNameByMemoryId: sourceNamesForMemories({
            memories: eligibleMemories,
            projectPath: options.projectPath,
            workspace,
        }),
    };
    const trimmedNewMemories = trimMemoriesToBudgetV2(
        options.sessionId,
        newMemories,
        Math.max(
            1,
            Math.floor(
                (options.memoryInjectionBudgetTokens ?? DEFAULT_MEMORY_BUDGET_TOKENS) * 0.25,
            ),
        ),
        newMemoryRenderOptions,
    ).renderOrder;
    const deltaMemories = [
        ...trimmedNewMemories,
        ...eligibleMemories.filter((memory) => forcedMemoryIds.has(memory.id)),
    ];
    const newMemoriesBlock = renderMemoryBlockV2(
        deltaMemories,
        "new-memories",
        newMemoryRenderOptions,
    );
    if (newMemoriesBlock) blocks.push(newMemoriesBlock);

    const profileBlock = renderNewUserProfileBlock(options, markers);
    if (profileBlock) blocks.push(profileBlock);

    // v2 faithful facts: session_facts is retired as a render source. Fresh
    // facts reach the agent as promoted memories via the new-memories block
    // above (maxMemoryId watermark), not via a <session_facts> delta here.

    const renderedNewMemoryIds = newMemoriesBlock ? deltaMemories.map((memory) => memory.id) : [];
    const text =
        blocks.length === 0
            ? M1_EMPTY_PLACEHOLDER
            : `<session-history-since>\n${blocks.join("\n")}\n</session-history-since>`;
    const pressureBlocks = blocks.filter((block) => block !== memoryUpdates.block);
    return {
        text,
        memoryUpdateCount: memoryUpdates.count,
        renderedMemoryIds: renderedNewMemoryIds,
        pressureTokens:
            pressureBlocks.length === 0
                ? 0
                : estimateTokens(
                      `<session-history-since>\n${pressureBlocks.join("\n")}\n</session-history-since>`,
                  ),
        hardMemory: {
            updateLines: memoryUpdatesLines(memoryUpdates.block),
            newMemories: newMemoriesBlock,
        },
        deltaMemories: newMemoriesBlock ? deltaMemories : [],
    };
}

/** The header line of a <memory-updates> block. */
export const MEMORY_UPDATES_HEADER =
    "These memories changed since the snapshot below — trust these:";
/** At most this many full correction lines render in one m[1]; markers excluded. */
export const M1_CORRECTION_RECORD_CAP = 40;
/** Agent fragments may use this share of the memory text budget. */
export const M1_CORRECTION_ALLOWANCE_RATIO = 0.25;
/** Below this many m[0] tokens the m[1]/m[0] ratio is not a meaningful bound. */
export const M0_DRIFT_RATIO_FLOOR_TOKENS = 500;
export const M1_DRIFT_RATIO = 0.15;
/** m[1] may not exceed this share of the history budget. */
export const M1_ABSOLUTE_CAP_RATIO = 0.2;

/**
 * The memory part of the m[1] a HARD fold rendered: the lines of its
 * <memory-updates> block (normally none) and its <new-memories> block. Later
 * SOFT passes replay both byte for byte and append agent fragments after the lines.
 */
export interface HardMemoryBlock {
    updateLines: string[];
    newMemories: string;
}

/** The correction lines inside a rendered <memory-updates> block. */
export function memoryUpdatesLines(block: string): string[] {
    if (!block) return [];
    const open = "<memory-updates>\n";
    const close = "\n</memory-updates>";
    const start = block.indexOf(open);
    const end = block.lastIndexOf(close);
    if (start < 0 || end < start) return [];
    const body = block.slice(start + open.length, end).split("\n");
    return body[0] === MEMORY_UPDATES_HEADER ? body.slice(1) : body;
}

export function renderMemoryUpdatesFromLines(lines: readonly string[]): string {
    return lines.length === 0
        ? ""
        : `<memory-updates>\n${[MEMORY_UPDATES_HEADER, ...lines].join("\n")}\n</memory-updates>`;
}

export function serializeHardMemoryBlock(block: HardMemoryBlock): string {
    return JSON.stringify(block);
}

export function parseHardMemoryBlock(serialized: string): HardMemoryBlock {
    try {
        const parsed = JSON.parse(serialized) as Partial<HardMemoryBlock>;
        return {
            updateLines: Array.isArray(parsed.updateLines) ? parsed.updateLines : [],
            newMemories: typeof parsed.newMemories === "string" ? parsed.newMemories : "",
        };
    } catch {
        return { updateLines: [], newMemories: "" };
    }
}

/**
 * The memory blocks of a cached m[1] written before applied projections existed,
 * taken byte for byte from the cached text. Upgrading never reconstructs what was
 * served from current memory rows.
 */
export function legacyMemoryBlockFromCachedM1(cachedM1: string): HardMemoryBlock {
    const updatesStart = cachedM1.indexOf("<memory-updates>\n");
    const updatesEnd = cachedM1.indexOf("\n</memory-updates>");
    const updates =
        updatesStart >= 0 && updatesEnd > updatesStart
            ? cachedM1.slice(updatesStart, updatesEnd + "\n</memory-updates>".length)
            : "";
    const newStart = cachedM1.indexOf("<new-memories>\n");
    const newEnd = cachedM1.indexOf("\n</new-memories>");
    return {
        updateLines: memoryUpdatesLines(updates),
        newMemories:
            newStart >= 0 && newEnd > newStart
                ? cachedM1.slice(newStart, newEnd + "\n</new-memories>".length)
                : "",
    };
}

/** Tokens m[1] may still take before it would cross a refold bound. */
export function m1PressureHeadroom(args: {
    independentTokens: number;
    m0Tokens: number | null;
    historyBudgetTokens: number;
}): number {
    let cap = args.historyBudgetTokens * M1_ABSOLUTE_CAP_RATIO;
    if (args.m0Tokens !== null && args.m0Tokens >= M0_DRIFT_RATIO_FLOOR_TOKENS)
        cap = Math.min(cap, args.m0Tokens * M1_DRIFT_RATIO);
    return Math.max(0, cap - args.independentTokens);
}

/**
 * Tokens set aside inside the correction allowance for stale-memory markers only:
 * this fixed amount, or half the allowance when the allowance is smaller than twice it.
 */
export const M1_MARKER_RESERVE_TOKENS = 200;
/** The aggregate overflow line lists memory ids until the list would exceed this many characters. */
export const M1_OVERFLOW_ID_LIST_CHARS = 120;

/**
 * The one aggregate line that stands for every agent edit this session could not
 * show even as a marker. It names how many edits wait for the next rebuild and as
 * many of their memory ids as fit a bounded length.
 */
export function renderMemoryEditOverflowLine(memoryIds: readonly number[], count: number): string {
    const unique = [...new Set(memoryIds)];
    let listed = "";
    for (const id of unique) {
        const next = listed ? `${listed},${id}` : `${id}`;
        if (next.length > M1_OVERFLOW_ID_LIST_CHARS) {
            listed = `${listed},…`;
            break;
        }
        listed = next;
    }
    return `  <more-memory-edits count="${count}" ids="${listed}" note="${count} more memory edits apply at the next rebuild; read them with ctx_search"/>`;
}

/**
 * The memory <memory-updates> block of a busting SOFT pass, built without reading
 * memory rows or the mutation log. It is the replayed HARD lines, every fragment
 * committed by an earlier SOFT (unchanged), and then this session's newer agent
 * fragments in order. Every new fragment leaves a visible trace:
 *   1. its full lines when they fit the correction allowance (a share of the memory
 *      budget, header included, minus the marker reserve), the 40-line cap and the
 *      refold headroom;
 *   2. otherwise one stale-memory marker, paid from a fixed marker reserve that full
 *      fragments never use;
 *   3. once the reserve is spent, it joins one aggregate overflow line at the end,
 *      which counts and lists every such edit. Later fragments join that line too,
 *      so it stays last; its bytes grow with its count.
 * Committed full fragments and markers never move or shrink. Shared by the OpenCode
 * and Pi renderers.
 */
export function composeSoftMemoryUpdates(args: {
    db: Database;
    sessionId: string;
    projectPath?: string;
    dashboardAfterId?: number;
    baselineMemoryIds?: readonly number[];
    maxMemoryId?: number;
    projection: AppliedProjection;
    memoryBudgetTokens: number;
    historyBudgetTokens: number;
    independentTokens: number;
    m0Tokens: () => number | null;
}): { block: string; projection: AppliedProjection; newFragments: number } {
    const hard = parseHardMemoryBlock(args.projection.hardMemoryBlock);
    const committed = args.projection.committed.filter((fragment) => fragment.form !== "overflow");
    const overflowEntry = args.projection.committed.find(
        (fragment) => fragment.form === "overflow",
    );
    let overflow = overflowEntry
        ? {
              id: overflowEntry.id,
              memoryIds: [...(overflowEntry.overflowIds ?? [])],
              count: overflowEntry.overflowCount ?? 0,
              dashboardLogId: overflowEntry.dashboardLogId,
          }
        : null;
    const processedThrough = Math.max(
        args.projection.fragmentWatermark,
        ...args.projection.committed.map((fragment) => fragment.id),
    );
    const pending = loadAgentFragmentsAfter(args.db, args.sessionId, processedThrough);
    if (args.projectPath) {
        pending.push(
            ...loadDashboardFragmentsAfter(
                args.db,
                args.projectPath,
                Math.max(
                    args.dashboardAfterId ?? 0,
                    ...args.projection.committed.map((f) => f.dashboardLogId ?? 0),
                ),
                args.baselineMemoryIds ?? [],
                args.maxMemoryId ?? 0,
            ),
        );
    }
    if (pending.length > 0) {
        const headerTokens = estimateTokens(
            `<memory-updates>\n${MEMORY_UPDATES_HEADER}\n</memory-updates>\n`,
        );
        const lineTokens = (items: readonly string[]) =>
            items.reduce((sum, line) => sum + estimateTokens(`${line}\n`), 0);
        let usedFull =
            headerTokens +
            lineTokens(hard.updateLines) +
            lineTokens(committed.filter((f) => f.form === "full").flatMap((f) => f.lines));
        let usedMarkers = lineTokens(
            committed.filter((f) => f.form === "marker").flatMap((f) => f.lines),
        );
        let fullLines =
            hard.updateLines.length +
            committed
                .filter((fragment) => fragment.form === "full")
                .reduce((sum, fragment) => sum + fragment.lines.length, 0);
        const allowance = Math.floor(args.memoryBudgetTokens * M1_CORRECTION_ALLOWANCE_RATIO);
        const markerReserve = Math.min(M1_MARKER_RESERVE_TOKENS, Math.floor(allowance / 2));
        // The reserve is carved out of the allowance; the refold headroom limits only
        // full fragments, so markers keep their reserve whatever the headroom.
        const fullBudget = Math.min(
            allowance - markerReserve,
            m1PressureHeadroom({
                independentTokens: args.independentTokens,
                m0Tokens: args.m0Tokens(),
                historyBudgetTokens: args.historyBudgetTokens,
            }),
        );
        for (const fragment of pending) {
            if (!overflow) {
                const fullCost = lineTokens(fragment.lines);
                if (
                    usedFull + fullCost <= fullBudget &&
                    fullLines + fragment.lines.length <= M1_CORRECTION_RECORD_CAP
                ) {
                    committed.push({
                        id: fragment.id,
                        ...(fragment.dashboardLogId === undefined
                            ? {}
                            : { dashboardLogId: fragment.dashboardLogId }),
                        form: "full",
                        lines: fragment.lines,
                        visibleTexts: fragment.visibleTexts,
                    });
                    usedFull += fullCost;
                    fullLines += fragment.lines.length;
                    continue;
                }
                const marker = renderStaleFragmentMarker(fragment);
                const markerCost = lineTokens([marker]);
                if (usedMarkers + markerCost <= markerReserve) {
                    committed.push({
                        id: fragment.id,
                        ...(fragment.dashboardLogId === undefined
                            ? {}
                            : { dashboardLogId: fragment.dashboardLogId }),
                        form: "marker",
                        lines: [marker],
                        visibleTexts: [],
                    });
                    usedMarkers += markerCost;
                    continue;
                }
                overflow = {
                    id: fragment.id,
                    memoryIds: [],
                    count: 0,
                    dashboardLogId: undefined as number | undefined,
                };
            }
            overflow.id = Math.max(overflow.id, fragment.id);
            if (fragment.dashboardLogId !== undefined)
                overflow.dashboardLogId = fragment.dashboardLogId;
            overflow.memoryIds.push(...fragment.memoryIds);
            overflow.count += 1;
        }
    }
    const nextCommitted: CommittedFragment[] = [...committed];
    if (overflow)
        nextCommitted.push({
            id: overflow.id,
            ...(overflow.dashboardLogId === undefined
                ? {}
                : { dashboardLogId: overflow.dashboardLogId }),
            form: "overflow",
            lines: [renderMemoryEditOverflowLine(overflow.memoryIds, overflow.count)],
            visibleTexts: [],
            overflowIds: overflow.memoryIds,
            overflowCount: overflow.count,
        });
    return {
        block: renderMemoryUpdatesFromLines([
            ...hard.updateLines,
            ...nextCommitted.flatMap((fragment) => fragment.lines),
        ]),
        projection: { ...args.projection, committed: nextCommitted },
        newFragments: nextCommitted.length - args.projection.committed.length,
    };
}

export function renderM1(
    options: M0M1RenderOptions,
    markers: M0SnapshotMarkers,
    renderedMemoryIds: readonly number[] = [],
): string {
    return renderM1WithMetadata(options, markers, renderedMemoryIds).text;
}

function decodeM0Bytes(bytes: Buffer | Uint8Array | null): string | null {
    if (!bytes) return null;
    return Buffer.from(bytes.buffer, bytes.byteOffset, bytes.byteLength).toString("utf8");
}

interface CachedM0M1Row {
    memory_block_count?: number | null;
    cached_m0_score_selection_watermark: number;
    cached_m0_bytes: Buffer | Uint8Array | null;
    cached_m0_mural_data_url: string | null;
    cached_m0_mural_hash: string | null;
    cached_m1_bytes: Buffer | Uint8Array | null;
    cached_m0_project_memory_epoch: number | null;
    cached_m0_workspace_fingerprint: string | null;
    cached_m0_project_user_profile_version: number | null;
    cached_m0_max_compartment_seq: number | null;
    cached_m0_max_memory_id: number | null;
    cached_m0_max_mutation_id: number | null;
    cached_m0_max_memory_mutation_id: number | null;
    cached_m0_project_docs_hash: string | null;
    cached_m0_materialized_at: number | null;
    cached_m0_session_facts_version: number | null;
    cached_m0_upgrade_state: string | null;
    cached_m0_system_hash: string | null;
    cached_m0_tool_set_hash: string | null;
    cached_m0_model_key: string | null;
    cached_m0_project_identity: string | null;
    cached_m0_last_baseline_end_message_id: string | null;
    cached_trim_partial?: number;
    memory_block_ids: string | null;
}

function toBuffer(value: Buffer | Uint8Array): Buffer {
    return Buffer.isBuffer(value)
        ? value
        : Buffer.from(value.buffer, value.byteOffset, value.byteLength);
}

function bufferEqualsNullable(
    left: Buffer | Uint8Array | null,
    right: Buffer | Uint8Array | null,
): boolean {
    if (left === null || right === null) return left === right;
    return toBuffer(left).equals(toBuffer(right));
}

function parseMemoryBlockIds(raw: string | null): number[] {
    if (!raw) return [];
    try {
        const parsed = JSON.parse(raw) as unknown;
        if (!Array.isArray(parsed)) return [];
        return parsed.filter((value): value is number => typeof value === "number");
    } catch {
        return [];
    }
}

/**
 * Callers normally pass getOrCreateSessionMeta(), which already carries the
 * persisted mural payload. A lean process-local state leaves cache extras
 * undefined; fill the mural and score watermark from the persisted row, but only
 * when that row holds the exact m[0] bytes the state holds, so a stale row can
 * never pose as the served image or score view.
 */
export function hydrateCachedM0Mural(db: Database, sessionId: string, state: M0M1State): void {
    if (!state.cachedM0Bytes) return;
    if (
        state.cachedM0MuralDataUrl !== undefined &&
        state.cachedM0ScoreSelectionWatermark !== undefined
    )
        return;
    const row = readCachedM0M1Row(db, sessionId);
    if (row && bufferEqualsNullable(row.cached_m0_bytes, state.cachedM0Bytes)) {
        state.cachedM0ScoreSelectionWatermark = row.cached_m0_score_selection_watermark ?? 0;
        state.cachedM0MuralDataUrl = row.cached_m0_mural_data_url ?? null;
        state.cachedM0MuralHash = row.cached_m0_mural_hash ?? null;
    }
}

function readCachedM0M1Row(
    db: Database,
    sessionId: string,
    includePartialBoundary = false,
): CachedM0M1Row | null {
    return db
        .transaction(() => {
            const row = db
                .prepare(
                    `SELECT ${sessionRenderCacheSelect("cached_m0_bytes")},
                memory_block_count,
                cached_m0_score_selection_watermark,
                ${sessionRenderCacheSelect("cached_m0_mural_data_url")},
                cached_m0_mural_hash,
                ${sessionRenderCacheSelect("cached_m1_bytes")},
                cached_m0_project_memory_epoch,
                cached_m0_workspace_fingerprint,
                cached_m0_project_user_profile_version,
                cached_m0_max_compartment_seq,
                cached_m0_max_memory_id,
                cached_m0_max_mutation_id,
                cached_m0_max_memory_mutation_id,
                cached_m0_project_docs_hash,
                cached_m0_materialized_at,
                cached_m0_session_facts_version,
                ${sessionRenderCacheSelect("cached_m0_upgrade_state")},
                cached_m0_system_hash,
                cached_m0_tool_set_hash,
                cached_m0_model_key,
                cached_m0_project_identity,
                cached_m0_last_baseline_end_message_id${includePartialBoundary ? `, ${CACHED_TRIM_PARTIAL_SQL} AS cached_trim_partial` : ""}
            FROM session_meta
              WHERE session_id = ?`,
                )
                .get(sessionId) as CachedM0M1Row | null;
            return row
                ? {
                      ...row,
                      memory_block_ids: readSessionMetaCollection(
                          db,
                          sessionId,
                          "memory_block_ids",
                      ) as string | null,
                  }
                : null;
        })
        .deferred();
}

function markersFromCachedRow(row: CachedM0M1Row): M0SnapshotMarkers | null {
    if (!row.cached_m0_bytes) return null;
    const cachedUpgradeIdentity = decodeCachedM0UpgradeIdentity(row.cached_m0_upgrade_state);
    if (row.cached_m0_project_memory_epoch === null) return null;
    if (row.cached_m0_project_user_profile_version === null) return null;
    if (row.cached_m0_max_compartment_seq === null) return null;
    if (row.cached_m0_max_memory_id === null) return null;
    if (row.cached_m0_max_mutation_id === null) return null;
    if (row.cached_m0_max_memory_mutation_id === null) return null;
    if (row.cached_m0_session_facts_version === null) return null;
    return {
        projectMemoryEpoch: row.cached_m0_project_memory_epoch,
        workspaceFingerprint: row.cached_m0_workspace_fingerprint,
        projectUserProfileVersion: row.cached_m0_project_user_profile_version,
        maxCompartmentSeq: row.cached_m0_max_compartment_seq,
        maxMemoryId: row.cached_m0_max_memory_id,
        maxMutationId: row.cached_m0_max_mutation_id,
        maxMemoryMutationId: row.cached_m0_max_memory_mutation_id,
        projectDocsHash: row.cached_m0_project_docs_hash ?? "",
        materializedAt: row.cached_m0_materialized_at ?? 0,
        scoreSelectionWatermark: row.cached_m0_score_selection_watermark ?? 0,
        sessionFactsVersion: row.cached_m0_session_facts_version,
        upgradeState: cachedUpgradeIdentity.upgradeState,
        compartmentRenderEpoch: cachedUpgradeIdentity.compartmentRenderEpoch,
        memoryRenderEpoch: cachedUpgradeIdentity.memoryRenderEpoch,
        systemHash: row.cached_m0_system_hash ?? "",
        toolSetHash: row.cached_m0_tool_set_hash ?? "",
        toolDefinitionsHash: readCachedM0ToolDefinitionsHash(row.cached_m0_upgrade_state),
        modelKey: row.cached_m0_model_key ?? "",
        projectIdentity: row.cached_m0_project_identity ?? null,
        muralHash: row.cached_m0_mural_hash ?? null,
        muralEnabled: cachedUpgradeIdentity.muralEnabled,
        renderBudgetIdentity: cachedUpgradeIdentity.renderBudgetIdentity,
        renderedBudgets: cachedUpgradeIdentity.renderedBudgets,
    };
}

function cachedRowMatchesState(row: CachedM0M1Row, state: M0M1State): boolean {
    return (
        bufferEqualsNullable(row.cached_m0_bytes, state.cachedM0Bytes) &&
        (row.cached_m0_mural_data_url ?? null) === (state.cachedM0MuralDataUrl ?? null) &&
        (row.cached_m0_mural_hash ?? null) === (state.cachedM0MuralHash ?? null) &&
        row.cached_m0_project_memory_epoch === state.cachedM0ProjectMemoryEpoch &&
        (row.cached_m0_workspace_fingerprint ?? null) ===
            (state.cachedM0WorkspaceFingerprint ?? null) &&
        row.cached_m0_project_user_profile_version === state.cachedM0ProjectUserProfileVersion &&
        row.cached_m0_max_compartment_seq === state.cachedM0MaxCompartmentSeq &&
        row.cached_m0_max_memory_id === state.cachedM0MaxMemoryId &&
        row.cached_m0_max_mutation_id === state.cachedM0MaxMutationId &&
        row.cached_m0_max_memory_mutation_id === state.cachedM0MaxMemoryMutationId &&
        // Project-docs hash is inert for CAS decisions: byte-different m[0] rows
        // fail the buffer compare above, while hash-only drift with identical bytes
        // must still refresh m[1] against the current cached prefix.
        row.cached_m0_materialized_at === state.cachedM0MaterializedAt &&
        row.cached_m0_session_facts_version === state.cachedM0SessionFactsVersion &&
        (row.cached_m0_upgrade_state ?? null) === (state.cachedM0UpgradeState ?? null) &&
        (row.cached_m0_system_hash ?? "") === (state.cachedM0SystemHash ?? "") &&
        (row.cached_m0_tool_set_hash ?? "") === (state.cachedM0ToolSetHash ?? "") &&
        piModelRefToCanonical(row.cached_m0_model_key ?? "") ===
            piModelRefToCanonical(state.cachedM0ModelKey ?? "") &&
        (row.cached_m0_project_identity ?? null) === (state.cachedM0ProjectIdentity ?? null)
    );
}

function applyCachedRowToState(state: M0M1State, row: CachedM0M1Row): void {
    state.memoryBlockCount =
        typeof row.memory_block_count === "number" ? row.memory_block_count : null;
    const markers = markersFromCachedRow(row);
    if (!row.cached_m0_bytes || !row.cached_m1_bytes || !markers) {
        throw new RenderM1InvalidMarkersError(state.sessionId);
    }
    state.cachedM0Bytes = toBuffer(row.cached_m0_bytes);
    state.cachedM0MuralDataUrl = row.cached_m0_mural_data_url ?? null;
    state.cachedM0MuralHash = row.cached_m0_mural_hash ?? null;
    state.cachedM1Bytes = toBuffer(row.cached_m1_bytes);
    state.cachedM0TrimBoundaryId = row.cached_m0_last_baseline_end_message_id || null;
    state.cachedM0TrimBoundaryPartial = row.cached_trim_partial === 1;
    state.cachedM0ProjectMemoryEpoch = markers.projectMemoryEpoch;
    state.cachedM0WorkspaceFingerprint = markers.workspaceFingerprint;
    state.cachedM0ProjectUserProfileVersion = markers.projectUserProfileVersion;
    state.cachedM0MaxCompartmentSeq = markers.maxCompartmentSeq;
    state.cachedM0MaxMemoryId = markers.maxMemoryId;
    state.cachedM0MaxMutationId = markers.maxMutationId;
    state.cachedM0MaxMemoryMutationId = markers.maxMemoryMutationId;
    state.cachedM0ProjectDocsHash = markers.projectDocsHash;
    state.cachedM0MaterializedAt = markers.materializedAt;
    state.cachedM0ScoreSelectionWatermark = markers.scoreSelectionWatermark ?? 0;
    state.cachedM0SessionFactsVersion = markers.sessionFactsVersion;
    state.cachedM0UpgradeState = withCachedM0ToolDefinitionsHash(
        encodeCachedM0UpgradeIdentity(
            markers.upgradeState,
            markers.compartmentRenderEpoch,
            markers.muralEnabled,
            markers.renderBudgetIdentity,
            markers.memoryRenderEpoch,
            markers.renderedBudgets ?? null,
        ),
        markers.toolDefinitionsHash ?? null,
    );
    state.cachedM0SystemHash = markers.systemHash;
    state.cachedM0ToolSetHash = markers.toolSetHash;
    state.cachedM0ModelKey = markers.modelKey;
    state.cachedM0ProjectIdentity = markers.projectIdentity;
    state.snapshotMarkers = markers;
}

function replayCachedM1(state: M0M1State): string {
    if (!state.cachedM1Bytes) {
        throw new RenderM1InvalidMarkersError(state.sessionId);
    }
    return decodeM0Bytes(state.cachedM1Bytes) ?? M1_EMPTY_PLACEHOLDER;
}

/**
 * The applied tuple for a cached pair that has none: one written before applied
 * projections existed, or by a build that did not record one. Its memory blocks are
 * the cached m[1] bytes, never a reconstruction from memory rows. A session with no
 * tuple at all cannot have committed fragments yet, so every fragment it has is
 * pending; one whose tuple belongs to another baseline already shows its fragments
 * in those cached bytes, so only newer fragments are pending.
 */
function legacyProjection(
    db: Database,
    sessionId: string,
    projectPath: string | undefined,
    row: CachedM0M1Row,
): AppliedProjection {
    const cachedM1 = row.cached_m1_bytes ? (decodeM0Bytes(row.cached_m1_bytes) ?? "") : "";
    return legacyProjectionFromCachedM1(db, sessionId, projectPath, cachedM1);
}

/** The legacy applied tuple for cached m[1] text; shared by the OpenCode and Pi renderers. */
export function legacyProjectionFromCachedM1(
    db: Database,
    sessionId: string,
    projectPath: string | undefined,
    cachedM1: string,
): AppliedProjection {
    return {
        generation: 0,
        hardMemoryBlock: serializeHardMemoryBlock(legacyMemoryBlockFromCachedM1(cachedM1)),
        fragmentWatermark: hasAppliedSnapshot(db, sessionId, projectPath)
            ? maxAgentFragmentId(db, sessionId)
            : 0,
        committed: [],
        legacy: true,
    };
}

function softRefreshCachedM1(options: M0M1RenderOptions): RenderM1Result {
    const steps = new WriteTransactionSteps();
    options.beforeCacheCommitForTest?.();
    options.db.exec("BEGIN IMMEDIATE");
    const transactionStartedAt = performance.now();
    steps.reset();
    try {
        const headBefore = readStoredHead(options.db, options.sessionId);
        const row = readCachedM0M1Row(options.db, options.sessionId);
        if (!row || !cachedRowMatchesState(row, options.state)) {
            options.db.exec("ROLLBACK");
            // Post-ROLLBACK fallback read is intentionally NOT wrapped in a
            // transaction: readCachedM0M1Row is a SINGLE atomic SELECT, so
            // SQLite guarantees m0/m1/markers all come from the same committed
            // row — a torn cross-column read is impossible. If another sibling
            // commits between ROLLBACK and this read we simply adopt that newer
            // (still self-consistent) row, which is correct. Wrapping a single
            // SELECT in BEGIN/COMMIT would add write-lock contention on this hot
            // path (every cache-busting pass) for zero consistency gain.
            const sibling = readCachedM0M1Row(options.db, options.sessionId, true);
            if (!sibling) throw new RenderM1InvalidMarkersError(options.sessionId);
            applyCachedRowToState(options.state, sibling);
            const replayed = replayCachedM1(options.state);
            return {
                text: replayed,
                memoryUpdateCount: 0,
                renderedMemoryIds: [],
                // A sibling's bytes are measured whole.
                pressureTokens: replayed === M1_EMPTY_PLACEHOLDER ? 0 : estimateTokens(replayed),
                wrapupPublicationUnconfirmed:
                    options.skipPressureRefold === true &&
                    !cachedHistoryCoversLatestCompartment(
                        getCompartments(options.db, options.sessionId),
                        options.state.cachedM0MaxCompartmentSeq ?? -1,
                        options.state.cachedM0TrimBoundaryId ?? null,
                    ),
            };
        }

        steps.mark("staleCheck");
        const markers = markersFromCachedRow(row);
        if (!markers) throw new RenderM1InvalidMarkersError(options.sessionId);
        const renderedM0Ids = readCachedM0MemoryIds(
            row.cached_m0_upgrade_state,
            parseMemoryBlockIds(row.memory_block_ids),
            markers.maxMemoryId,
        );
        const m0Text = decodeM0Bytes(row.cached_m0_bytes) ?? "";
        const soft = renderSoftM1(
            options,
            markers,
            readAppliedProjection(options.db, options.sessionId, options.projectPath, m0Text) ??
                legacyProjection(options.db, options.sessionId, options.projectPath, row),
            m0Text,
            renderedM0Ids,
        );
        const rendered = soft.result;
        // Ids shown in full: the served manifest, plus agent fragments shown in full.
        const visibleMemoryIds = [
            ...new Set([
                ...parseMemoryBlockIds(row.memory_block_ids),
                ...renderedM0Ids,
                ...soft.projection.committed.flatMap((fragment) =>
                    fragment.visibleTexts.map((shown) => shown.id),
                ),
            ]),
        ];
        const m1Bytes = Buffer.from(rendered.text, "utf8");
        const visibleIdsJson = JSON.stringify(visibleMemoryIds);
        const baselineEndMessageId = getLastCompartmentEndMessageId(options.db, options.sessionId);
        const baselineEndPartial =
            baselineEndMessageId != null &&
            isPartialCompartmentEnd(options.db, options.sessionId, baselineEndMessageId);
        steps.mark("m1Render");

        options.db
            .transaction(() => {
                writeSessionRenderCache(options.db, options.sessionId, "cached_m1_bytes", m1Bytes);
                writeSessionMetaCollection(
                    options.db,
                    options.sessionId,
                    "memory_block_ids",
                    visibleIdsJson,
                );
                writeSessionRenderCache(
                    options.db,
                    options.sessionId,
                    "cached_m0_upgrade_state",
                    withCachedM0MemoryIds(row.cached_m0_upgrade_state, renderedM0Ids),
                );
                options.db
                    .prepare(
                        `UPDATE session_meta
                    SET cached_m0_last_baseline_end_message_id = ?,
                        memory_block_count = ?
                  WHERE session_id = ?`,
                    )
                    .run(baselineEndMessageId, visibleMemoryIds.length, options.sessionId);
            })
            .immediate();
        writeSoftProjection(options.db, {
            sessionId: options.sessionId,
            projectPath: options.projectPath,
            m0Text,
            projection: soft.projection,
        });
        steps.mark("sessionMeta");
        if (
            !bufferEqualsNullable(row.cached_m1_bytes, m1Bytes) ||
            row.cached_m0_last_baseline_end_message_id !== baselineEndMessageId
        )
            options.onM1Commit?.();
        raiseForHeadWrite(options.db, options.sessionId, headBefore);
        options.db.exec("COMMIT");
        options.state.memoryBlockCount = visibleMemoryIds.length;
        steps.mark("commit");
        logSlowWriteTransaction(
            "opencode_soft_refresh_cache",
            transactionStartedAt,
            undefined,
            performance.now(),
            steps.durations,
        );
        options.state.cachedM1Bytes = m1Bytes;
        options.state.cachedM0TrimBoundaryId = baselineEndMessageId;
        options.state.cachedM0TrimBoundaryPartial = baselineEndPartial;
        options.state.cachedM0UpgradeState = withCachedM0MemoryIds(
            row.cached_m0_upgrade_state,
            renderedM0Ids,
        );
        options.state.snapshotMarkers = markers;
        return rendered;
    } catch (error) {
        try {
            options.db.exec("ROLLBACK");
        } catch {
            // already rolled back
        }
        throw error;
    }
}

function prependM0M1Messages(
    sessionId: string,
    messages: MessageLike[],
    m0Text: string,
    m1Text: string,
    mural?: { enabled: boolean; supportsVision: boolean; dataUrl?: string },
): number {
    // `syntheticHead` identifies the injected m0 and m1 message positions for
    // marker placement; `synthetic: true` marks their parts as injected context,
    // not real user turns.
    // OpenCode's `toModelMessagesEffect` filters on `ignored` (NOT `synthetic`),
    // so the blocks STILL reach the model — but its title-generation gate
    // (`ensureTitle`) counts a message as a real user turn only when not every
    // part is synthetic, and skips titling unless exactly one real user message
    // exists. Without the part-level `synthetic` flag, m[0]+m[1] add two
    // phantom user turns on the first message and permanently suppress the
    // session's auto-title (issue #129). Must NOT use `ignored` here — that
    // would strip the history
    // injection from the real model call.
    const muralImage =
        mural?.enabled && mural.supportsVision && mural.dataUrl
            ? { type: "file", mime: "image/png", url: mural.dataUrl, synthetic: true }
            : null;
    messages.unshift(
        {
            info: { role: "user", sessionID: sessionId, syntheticHead: true },
            parts: [
                {
                    type: "text",
                    text: m0Text.length > 0 ? m0Text : M0_EMPTY_BODY,
                    synthetic: true,
                },
                ...(muralImage ? [muralImage] : []),
            ],
        },
        {
            info: { role: "user", sessionID: sessionId, syntheticHead: true },
            parts: [{ type: "text", text: m1Text, synthetic: true }],
        },
    );
    return 2;
}

/**
 * Render a fresh m[0] from current DB state WITHOUT persisting it or taking the
 * materialize lock. Last-resort fallback for injectM0M1 when materialization
 * loses the lock (contention exhausted) AND there is no cached baseline to reuse
 * — e.g. the cache was cleared this pass by a history refresh and then a sibling
 * process held the lock. Dropping injection would send the model zero session
 * history; rendering fresh (un-cached) keeps history present for this pass while
 * the next pass re-materializes and persists. Mirrors Pi's renderM0Pi fallback.
 * Uses a plain read (no BEGIN IMMEDIATE) since we are explicitly NOT persisting.
 */
function renderFreshM0NonPersisted(options: M0M1RenderOptions): {
    m0Bytes: Buffer;
    snapshotMarkers: M0SnapshotMarkers;
    renderedMemoryIds: number[];
} {
    const projectPath = options.projectPath;
    const projectDirectory = options.projectDirectory;
    const workspace = resolveWorkspaceRenderContext({
        db: options.db,
        projectPath,
        workspaceIdentitySet: options.workspaceIdentitySet,
    });
    const snapshotMarkers = readCurrentM0SnapshotMarkers({
        db: options.db,
        sessionId: options.sessionId,
        projectPath,
        projectDirectory,
        injectDocs: options.injectDocs,
        memoryEnabled: options.memoryEnabled,
        muralEnabled: options.muralEnabled,
        memoryInjectionBudgetTokens: options.memoryInjectionBudgetTokens,
        historyBudgetTokens: options.historyBudgetTokens,
        historyBudgetPolicyIdentity: options.historyBudgetPolicyIdentity,
        hardSignals: options.hardSignals,
        workspaceIdentitySet: {
            identities: workspace.identities,
            namesByIdentity: workspace.namesByIdentity,
        },
    });
    const docs = readProjectDocsForM0(projectDirectory ?? "", options.injectDocs);
    snapshotMarkers.projectDocsHash = docs.canonicalHash;
    // CACHE STABILITY: materializedAt feeds the m[1] memory-expiry cutoff
    // (renderM1). It MUST be stable across consecutive fallback passes, or two
    // defer passes that straddle a memory's expires_at would render different
    // m[1] bytes with zero DB mutation. Never use live Date.now() here. Reuse
    // the last persisted materialization timestamp; if none exists (cache fully
    // cleared this pass), use 0 (stable: renders all memories with no expiry
    // filtering, deterministic across passes — matches Pi fallback).
    snapshotMarkers.materializedAt = options.state.cachedM0MaterializedAt ?? 0;
    // Compaction-off renders through the zero-compartment path here too.
    const projected = options.db
        .transaction(() =>
            projectCompartmentScores(
                options.db,
                options.sessionId,
                options.compactionOff ? [] : readM0Compartments(options.db, options.sessionId),
                readAppliedScoreWatermark(options.db, options.sessionId),
            ),
        )
        .deferred();
    snapshotMarkers.scoreSelectionWatermark = projected.watermark;
    const compartments = withCompartmentDates(
        options.db,
        options.sessionId,
        projected.compartments,
        options.temporalAwareness,
    );
    // Use the SAME frozen cutoff for the baseline memory read as m[1] does, so a
    // memory crossing expires_at between two fallback passes can't shift the m[0]
    // baseline bytes either (live Date.now() default would reintroduce drift).
    const memories = projectPath
        ? workspace.isWorkspaced
            ? getMemoriesByProjects(
                  options.db,
                  workspace.expandedIdentities,
                  ["active", "permanent"],
                  snapshotMarkers.materializedAt,
                  workspace.ownIdentities,
                  workspace.shareCategories,
              )
            : getMemoriesByProject(
                  options.db,
                  projectPath,
                  ["active", "permanent"],
                  snapshotMarkers.materializedAt,
              )
        : [];
    const userMemories =
        options.memoryEnabled === false ? [] : safeGetActiveUserMemories(options.db);
    const memoryBudget = options.memoryInjectionBudgetTokens ?? DEFAULT_MEMORY_BUDGET_TOKENS;
    const memoryRenderOptions: MemoryRenderOptions = {
        sourceNameByMemoryId: sourceNamesForMemories({
            memories,
            projectPath,
            workspace,
        }),
    };
    const trimmed = workspace.isWorkspaced
        ? trimWorkspaceMemoriesToBudgetV2(
              options.sessionId,
              memories,
              memoryBudget,
              workspace,
              memoryRenderOptions,
          )
        : trimMemoriesToBudgetV2(options.sessionId, memories, memoryBudget);
    const budget = historyLocalBudget(
        options.historyBudgetTokens ?? DEFAULT_HISTORY_BUDGET_TOKENS,
        snapshotMarkers.modelKey,
    );
    const mural =
        options.memoryEnabled === false
            ? undefined
            : (options.mural ??
              resolveMuralForM0(
                  options,
                  projectPath,
                  snapshotMarkers.modelKey,
                  memoryBudget,
                  "read-only",
              ));
    let decayPressureMultiplier = 1;
    let m0Text = renderM0({
        projectDocs: docs.renderedBlock,
        userProfileBaseline: userMemories,
        compartments,
        memories: trimmed.renderOrder,
        facts: [],
        memoryRenderOptions,
        historyBudgetTokens: budget,
        userProfileBudgetTokens: options.userProfileBudgetTokens,
        decayPressureMultiplier,
        mural,
    });
    let attempts = 0;
    while (budget > 0 && historySliceTokens(m0Text) > budget * 1.05 && attempts < 3) {
        decayPressureMultiplier *= 1.15;
        m0Text = renderM0({
            projectDocs: docs.renderedBlock,
            userProfileBaseline: userMemories,
            compartments,
            memories: trimmed.renderOrder,
            facts: [],
            memoryRenderOptions,
            historyBudgetTokens: budget,
            userProfileBudgetTokens: options.userProfileBudgetTokens,
            decayPressureMultiplier,
            mural,
        });
        attempts += 1;
    }
    if (m0Text.length === 0) m0Text = M0_EMPTY_BODY;
    options.state.cachedM0MuralDataUrl =
        mural?.enabled && mural.supportsVision ? (mural.dataUrl ?? null) : null;
    options.state.cachedM0MuralHash =
        mural?.enabled && mural.supportsVision ? (mural.contentHash ?? null) : null;
    snapshotMarkers.muralHash = options.state.cachedM0MuralHash;
    return {
        m0Bytes: Buffer.from(m0Text, "utf8"),
        snapshotMarkers,
        renderedMemoryIds: trimmed.renderOrder.map((memory) => memory.id),
    };
}

/**
 * Locate a stored compartment boundary in the live messages. A boundary on a row
 * the host never serves by id (OpenCode 2 instruction updates) is found through
 * the served row it stands for; the direct lookup runs first so every host whose
 * rows are all served by id reads nothing extra.
 */
function findBoundaryIndex(
    sessionId: string,
    messages: readonly MessageLike[],
    boundaryId: string,
): number {
    const direct = messages.findIndex((message) => message.info.id === boundaryId);
    if (direct >= 0) return direct;
    const served = resolveHostServedBoundaryId(sessionId, boundaryId);
    if (served === boundaryId) return -1;
    return messages.findIndex((message) => message.info.id === served);
}

// ── Prefix trim when the boundary row is not in the live array ──────────
//
// The trim cuts through the boundary row by id. When that row is not in the
// live array, nothing is cut and the whole window is served, exactly as before;
// what changes is only how the state is named and logged:
//   - The first persisted live row sorts after the boundary: the host window
//     starts past it (for example a resumed session whose loaded history begins
//     after the boundary). The summary covers nothing that is live, so there is
//     nothing to cut. That is a successful trim, reported once per boundary.
//   - Otherwise (the boundary sorts inside the window but its row is missing,
//     or it cannot be placed at all): a degraded state, counted per episode.
//     It heals without a cut here: every cache-busting pass moves the baseline
//     boundary to the latest compartment end (soft refresh or materialization),
//     and once that boundary is in the window the id trim applies again.
// The served bytes never depend on this classification, so it needs no state
// that must survive a restart.

interface AbsentBoundaryEpisode {
    boundary: string;
    passes: number;
}

const absentBoundaryEpisodeBySession = new BoundedSessionMap<AbsentBoundaryEpisode>(
    INJECTION_CACHE_MAX,
);
/**
 * Last "does the boundary sort before the window" verdict per session, keyed by
 * the boundary and the first persisted live row it was compared with. Both only
 * change when the host window or the baseline changes, so steady passes skip
 * the store lookups.
 */
const precedesVerdictBySession = new BoundedSessionMap<{
    boundary: string;
    firstLiveId: string;
    verdict: BoundaryWindowOrder;
}>(INJECTION_CACHE_MAX);
/**
 * Boundary already logged as sitting before the live window, so the "nothing to
 * cut" outcome is logged once per boundary rather than on every pass.
 */
const precedesWindowLoggedBySession = new BoundedSessionMap<string>(INJECTION_CACHE_MAX);

export function resetPrefixTrimFallbackState(sessionId: string): void {
    absentBoundaryEpisodeBySession.delete(sessionId);
    precedesVerdictBySession.delete(sessionId);
    precedesWindowLoggedBySession.delete(sessionId);
}

/**
 * Rows a host compaction places at the head of its window although they are
 * newer than the retained rows after them (OpenCode's filterCompacted returns
 * [compaction request, summary, retained tail, rest]). They say nothing about
 * where the window starts in persisted order.
 */
function isHostCompactionHeadRow(message: MessageLike): boolean {
    if ((message.info as { summary?: unknown }).summary === true) return true;
    return message.parts.some((part) => (part as { type?: unknown }).type === "compaction");
}

function firstPersistedLiveId(messages: readonly MessageLike[]): string | null {
    for (const message of messages) {
        const id = message.info.id;
        if (typeof id !== "string" || id.length === 0) continue;
        if (isHostRenderedSystemMessage(message) || isHostCompactionHeadRow(message)) continue;
        return id;
    }
    return null;
}

function textOfParts(parts: readonly unknown[]): string {
    return parts
        .map((part) => {
            const text = (part as { text?: unknown }).text;
            return typeof text === "string" ? text : "";
        })
        .join("");
}

/**
 * Read a native host compaction off the head of the messages the host served,
 * before anything in this pass trims them. `readMagicContextSummaryMessageId`
 * returns the summary row of Magic Context's own marker, which has the same
 * shape and is excluded along with any row carrying its placeholder text. It is
 * only called when the head has that shape, so ordinary passes read nothing.
 */
export function findHostCompactionWindow(
    messages: readonly MessageLike[],
    readMagicContextSummaryMessageId: () => string | null,
): HostCompactionWindow | null {
    const persisted: MessageLike[] = [];
    for (const message of messages) {
        if (persisted.length === 2) break;
        const id = message.info.id;
        if (typeof id !== "string" || id.length === 0) continue;
        if (isHostRenderedSystemMessage(message)) continue;
        persisted.push(message);
    }
    const [request, summary] = persisted;
    if (!request || !summary) return null;
    if (
        request.info.role !== "user" ||
        !request.parts.some((part) => (part as { type?: unknown }).type === "compaction")
    ) {
        return null;
    }
    const summaryInfo = summary.info as MessageLike["info"] & {
        parentID?: unknown;
        time?: { created?: unknown; completed?: unknown };
    };
    if (
        summaryInfo.role !== "assistant" ||
        summaryInfo.summary !== true ||
        summaryInfo.parentID !== request.info.id ||
        !summaryInfo.finish ||
        summaryInfo.error
    ) {
        return null;
    }
    const summaryMessageId = summary.info.id as string;
    if (textOfParts(summary.parts).includes(MARKER_SUMMARY_TEXT)) return null;
    if (summaryMessageId === readMagicContextSummaryMessageId()) return null;
    const completedAt =
        typeof summaryInfo.time?.completed === "number"
            ? summaryInfo.time.completed
            : summaryInfo.time?.created;
    if (typeof completedAt !== "number" || !Number.isFinite(completedAt)) return null;
    return {
        compactionMessageId: request.info.id as string,
        summaryMessageId,
        completedAt,
    };
}

/**
 * Where the boundary sorts against the first persisted live row: before it
 * (the window starts after the boundary), not before it, or unknown when the
 * store cannot order the two.
 */
type BoundaryWindowOrder = "precedes" | "not-before" | "unknown";

function boundaryOrderAgainstWindow(
    sessionId: string,
    boundary: string,
    firstLiveId: string,
): BoundaryWindowOrder {
    const cached = precedesVerdictBySession.get(sessionId);
    if (cached && cached.boundary === boundary && cached.firstLiveId === firstLiveId) {
        return cached.verdict;
    }
    let order: number | null = null;
    try {
        order = compareRawSessionMessageOrder(sessionId, boundary, firstLiveId);
        const served = resolveHostServedBoundaryId(sessionId, boundary);
        if (order === null && served !== boundary) {
            order = compareRawSessionMessageOrder(sessionId, served, firstLiveId);
        }
    } catch (error) {
        sessionLog(sessionId, `prefix trim: placing boundary ${boundary} failed:`, error);
        order = null;
    }
    const verdict: BoundaryWindowOrder =
        order === null || !Number.isFinite(order)
            ? "unknown"
            : order < 0
              ? "precedes"
              : "not-before";
    precedesVerdictBySession.set(sessionId, { boundary, firstLiveId, verdict });
    return verdict;
}

function logBoundaryPrecedesWindow(
    options: M0M1RenderOptions,
    boundary: string,
    firstLiveId: string,
): void {
    const { sessionId } = options;
    absentBoundaryEpisodeBySession.delete(sessionId);
    if (precedesWindowLoggedBySession.get(sessionId) === boundary) return;
    precedesWindowLoggedBySession.set(sessionId, boundary);
    // Earlier in the same pass, compartment injection may have cut through the
    // boundary and reduction may have removed empty tool-only steps after it.
    // Do not imply that the host omitted those rows from its window.
    sessionLog(
        sessionId,
        `prefix trim: boundary ${boundary} precedes the first remaining message ${firstLiveId}; rows between were cut with the summarized history or removed by reduction this pass; pass=${options.isCacheBustingPass ? "priced" : "defer"}; nothing to cut`,
    );
}

/** Classify and log a boundary missing from the live array. Never mutates messages. */
function classifyAbsentBoundary(
    options: M0M1RenderOptions,
    messages: readonly MessageLike[],
    boundary: string,
): PrefixTrimOutcome {
    const { sessionId } = options;
    const pass = options.isCacheBustingPass ? "priced" : "defer";
    const firstLiveId = firstPersistedLiveId(messages);
    const order =
        firstLiveId === null
            ? "unknown"
            : boundaryOrderAgainstWindow(sessionId, boundary, firstLiveId);
    if (firstLiveId !== null && order === "precedes") {
        logBoundaryPrecedesWindow(options, boundary, firstLiveId);
        return { status: "boundary-precedes-window" };
    }
    precedesWindowLoggedBySession.delete(sessionId);

    const current = absentBoundaryEpisodeBySession.get(sessionId);
    const episode = current && current.boundary === boundary ? current : { boundary, passes: 0 };
    episode.passes += 1;
    absentBoundaryEpisodeBySession.set(sessionId, episode);
    // Logged when the episode starts, and on every cache-busting pass: those are
    // the passes expected to heal it by moving the baseline boundary, so one
    // that stays degraded is worth seeing.
    if (episode.passes === 1 || options.isCacheBustingPass) {
        sessionLog(
            sessionId,
            `prefix trim: boundary ${boundary} absent from current messages; pass=${pass}; no in-pass trim applied (degraded pass ${episode.passes}; ${firstLiveId === null ? "no persisted live message to compare with" : `boundary does not sort before the first live message ${firstLiveId}`}; whole window served until a cache-busting pass moves the boundary into the window)`,
        );
    }
    return {
        status: "refused",
        refusal: order === "not-before" ? "boundary-not-in-request" : "boundary-unordered",
    };
}

function isSyntheticPrefixHead(message: MessageLike): boolean {
    if (
        message.info.id !== undefined ||
        message.info.role !== "user" ||
        message.parts.length === 0
    ) {
        return false;
    }
    return message.parts.every((part) => (part as { synthetic?: boolean }).synthetic === true);
}

/**
 * Freeze the host's source order before tag replay and tool pruning mutate the live array.
 * The IDs are evidence only: delivery trims surviving live objects and never restores old parts.
 */
export function capturePrefixTrimSourceOrder(
    messages: readonly MessageLike[],
): PrefixTrimSourceOrder {
    const messageIds: string[] = [];
    const seen = new Set<string>();
    let syntheticHeadCount = 0;
    let sawPersistedRow = false;
    let invalidReason: string | null = null;

    for (const message of messages) {
        const id = message.info.id;
        // OpenCode 2 renders instruction-update rows as id-less system messages
        // anywhere in history. They carry no row identity to order, so both
        // visible-boundary and persisted-order trimming preserve them.
        if (isHostRenderedSystemMessage(message)) continue;
        if (typeof id !== "string" || id.length === 0) {
            if (!sawPersistedRow && isSyntheticPrefixHead(message)) syntheticHeadCount += 1;
            // Any other message without an id (one another plugin's hook adds,
            // the host's step-limit notice, a provider-native checkpoint) has
            // no row in the store to order either. It is left out of the order,
            // and the trim places it by the identified rows after it.
            continue;
        }
        sawPersistedRow = true;
        if (seen.has(id)) {
            invalidReason = `source message id ${id} appears more than once`;
            break;
        }
        seen.add(id);
        messageIds.push(id);
    }

    return Object.freeze({
        messageIds: Object.freeze(messageIds),
        syntheticHeadCount,
        invalidReason,
    });
}

/**
 * Use persisted order to place a missing boundary in the captured host ID list.
 * This is evidence only: no missing message body is restored. A missing lookup,
 * duplicate or reordered window cannot prove a cut and keeps the refusal path.
 * On a cache-preserving pass, this removes the same identified covered rows as
 * visible-boundary trimming and keeps every ID-less system row. Hiding only a
 * fully covered boundary leaves request bytes unchanged, even on the first replay.
 * No new cache-bust permission or change to the prepared prefix is needed.
 */
function reanchorStoredBoundary(
    options: M0M1RenderOptions,
    boundary: string,
): PrefixTrimSourceOrder | undefined {
    if (!options.messages) return undefined;
    const source = options.prefixTrimSourceOrder ?? capturePrefixTrimSourceOrder(options.messages);
    if (source.invalidReason) return undefined;
    try {
        if (compareRawSessionMessageOrder(options.sessionId, boundary, boundary) !== 0)
            return undefined;
        const messageIds = [...source.messageIds];
        let previous: string | undefined;
        let insertion = messageIds.length;
        for (const [index, id] of messageIds.entries()) {
            if (previous) {
                const increasing = compareRawSessionMessageOrder(options.sessionId, previous, id);
                if (increasing === null || !Number.isFinite(increasing) || increasing >= 0)
                    return undefined;
            }
            const order = compareRawSessionMessageOrder(options.sessionId, boundary, id);
            if (order === null || !Number.isFinite(order) || order === 0) return undefined;
            if (order < 0 && insertion === messageIds.length) insertion = index;
            previous = id;
        }
        messageIds.splice(insertion, 0, boundary);
        return { ...source, messageIds };
    } catch {
        return undefined;
    }
}

function trimToPreparedPrefix(
    options: M0M1RenderOptions,
    prepared: Pick<
        InjectM0M1Result,
        | "preparedTrimBoundaryId"
        | "preparedTrimBoundaryPartial"
        | "m0RematerializedThisPass"
        | "materializationContentionRetryExhausted"
    >,
): PrefixTrimOutcome {
    if (options.compactionOff || !options.messages) return { status: "not-attempted" };
    const messages = options.messages;
    const boundary = prepared.preparedTrimBoundaryId;
    let outcome: PrefixTrimOutcome = { status: "not-required" };

    if (boundary) {
        const preserveBoundary =
            prepared.preparedTrimBoundaryPartial ??
            isPartialCompartmentEnd(options.db, options.sessionId, boundary);
        const retireDecisions = (messageIds: readonly string[]) => {
            // These messages were just removed because the injected history summary
            // covers them. Their saved search hints (or no-hint omissions) can go:
            // restoring raw history before this summary boundary requires a full rebuild
            // of the cached request prefix, so a new hint adds no extra cache miss.
            // A message hidden only by a branch switch must keep its saved decision.
            // Replaying a cached prefix must not write to SQLite. Record the covered
            // IDs in memory; postprocessing flushes them only when the host permits
            // a prefix rebuild, possibly on a later pass.
            queueAutoSearchHintDecisionRetirement(
                options.db,
                options.sessionId,
                new Set(messageIds),
            );
        };
        // Cut through the boundary where it sits in the live array. This is the
        // trim every host used before the source order existed, and the one Pi
        // uses on every pass. `reanchor` places a boundary missing from the
        // array by the store's order; a caller that already found the source
        // order unusable passes false, since re-anchoring needs that order.
        const trimAtVisibleBoundary = (reanchor: boolean): PrefixTrimOutcome => {
            const index = findBoundaryIndex(options.sessionId, messages, boundary);
            if (index >= 0) {
                const cut = index + (preserveBoundary ? 0 : 1);
                // Match source-order trimming: a summary is not proof that an
                // ID-less host instruction is dispensable. Retaining it here too
                // keeps request bytes unchanged if the host later hides only the
                // boundary on a cache-preserving pass.
                const unplaced = messages.slice(0, cut).filter(isHostRenderedSystemMessage);
                const removed = messages.splice(0, cut, ...unplaced);
                retireDecisions(
                    removed
                        .map((message) => message.info.id)
                        .filter((id): id is string => typeof id === "string"),
                );
                resetPrefixTrimFallbackState(options.sessionId);
                return { status: "applied" };
            }
            if (reanchor) {
                const reanchored = reanchorStoredBoundary(options, boundary);
                if (reanchored && reanchored.messageIds[0] !== boundary) {
                    return trimToPreparedPrefix(
                        { ...options, prefixTrimSourceOrder: reanchored },
                        prepared,
                    );
                }
            }
            return classifyAbsentBoundary(options, messages, boundary);
        };
        const sourceOrder = options.prefixTrimSourceOrder;
        if (sourceOrder) {
            const pass = options.isCacheBustingPass ? "priced" : "defer";
            const refuse = (reason: string, refusal: PrefixTrimRefusal): PrefixTrimOutcome => {
                sessionLog(
                    options.sessionId,
                    `prefix trim: boundary ${boundary}; pass=${pass}; no in-pass trim applied (${reason})`,
                );
                return { status: "refused", refusal };
            };
            // The source order is only a better witness than the live array
            // itself. When it cannot be used (a repeated id, or a live array
            // that does not follow it), the boundary is placed the way it was
            // before the source order existed: by its position in the live
            // array, or, when it is not there, by whether the live window
            // starts after it. A boundary id that appears more than once in
            // the live array proves no cut: the copy after the first would
            // still be served next to its summary. Only a boundary that still
            // cannot be placed is refused.
            const placeWithoutSourceOrder = (reason: string): PrefixTrimOutcome => {
                sessionLog(
                    options.sessionId,
                    `prefix trim: boundary ${boundary}; pass=${pass}; source order not usable (${reason}); placing the boundary by the live messages`,
                );
                const served = resolveHostServedBoundaryId(options.sessionId, boundary);
                const copies = messages.filter(
                    (message) => message.info.id === boundary || message.info.id === served,
                ).length;
                if (copies > 1)
                    return refuse(
                        `boundary ${boundary} appears ${copies} times in the live messages`,
                        "boundary-unordered",
                    );
                return trimAtVisibleBoundary(false);
            };
            if (sourceOrder.invalidReason) {
                outcome = placeWithoutSourceOrder(sourceOrder.invalidReason);
            } else {
                const sourcePosition = new Map<string, number>();
                sourceOrder.messageIds.forEach((id, index) => {
                    sourcePosition.set(id, index);
                });
                const boundaryPosition =
                    sourcePosition.get(boundary) ??
                    sourcePosition.get(resolveHostServedBoundaryId(options.sessionId, boundary));
                if (boundaryPosition === undefined) {
                    const reanchored = reanchorStoredBoundary(options, boundary);
                    outcome = reanchored
                        ? trimToPreparedPrefix(
                              { ...options, prefixTrimSourceOrder: reanchored },
                              prepared,
                          )
                        : refuse(
                              "boundary absent from immutable source order",
                              "boundary-unordered",
                          );
                } else {
                    let lastSourcePosition = -1;
                    let sawPersistedRow = false;
                    let firstLivePosition: number | undefined;
                    let firstLiveId: string | undefined;
                    let liveOrderError: string | null = null;
                    const retained: MessageLike[] = [];
                    // A message without an id has no row in the store, so the
                    // store cannot order it against the boundary. Its place is
                    // taken from the identified rows after it: it is cut if and
                    // only if a later identified live message sits at or before
                    // the boundary (a partial compartment end counts as at the
                    // boundary, although that row itself is kept). Otherwise,
                    // including when nothing identified follows it, it is kept.
                    // This matches the visible-boundary cut and the compartment
                    // injection, which cut everything before a visible boundary,
                    // and keeps a trailing notice on every pass. Host system
                    // rows met while such a message waits are queued with it, so
                    // the order of what is kept never changes.
                    let unplaced: MessageLike[] = [];
                    const placeUnplaced = (cut: boolean) => {
                        for (const message of unplaced) {
                            if (!cut || isHostRenderedSystemMessage(message))
                                retained.push(message);
                        }
                        unplaced = [];
                    };
                    for (const message of options.messages) {
                        const id = message.info.id;
                        if (isHostRenderedSystemMessage(message)) {
                            if (unplaced.length > 0) {
                                unplaced.push(message);
                                continue;
                            }
                            // Unplaced means a host system/instruction row without
                            // its own stable ID, not the injected synthetic user head. A
                            // neighbour cannot prove its coverage; even a covered
                            // instruction need not survive in a compartment summary.
                            // Retain it whether the boundary is visible or missing,
                            // so hiding the boundary on a cache-preserving pass
                            // cannot change the already-served request bytes.
                            // An identified location notice uses its own persisted
                            // order (OpenCode 2 seq), even with no raw-message ordinal.
                            retained.push(message);
                            continue;
                        }
                        if (typeof id !== "string" || id.length === 0) {
                            if (!sawPersistedRow && isSyntheticPrefixHead(message)) continue;
                            unplaced.push(message);
                            continue;
                        }
                        sawPersistedRow = true;
                        const position = sourcePosition.get(id);
                        if (position === undefined) {
                            liveOrderError = `live message ${id} is absent from immutable source order`;
                            break;
                        }
                        if (position <= lastSourcePosition) {
                            liveOrderError = `live message ${id} violates immutable source order`;
                            break;
                        }
                        if (firstLivePosition === undefined) {
                            firstLivePosition = position;
                            firstLiveId = id;
                        }
                        lastSourcePosition = position;
                        placeUnplaced(position <= boundaryPosition);
                        if (
                            position > boundaryPosition ||
                            (position === boundaryPosition && preserveBoundary)
                        )
                            retained.push(message);
                    }
                    placeUnplaced(false);
                    if (liveOrderError) {
                        outcome = placeWithoutSourceOrder(liveOrderError);
                    } else {
                        // The pre-edit message order shows the summarized-history boundary
                        // preceded the first live row, even if preparation or reduction
                        // removed the boundary. Log that here: the edited array alone
                        // would no longer contain the evidence for that ordering.
                        if (
                            firstLiveId &&
                            firstLivePosition !== undefined &&
                            firstLivePosition > boundaryPosition
                        ) {
                            logBoundaryPrecedesWindow(options, boundary, firstLiveId);
                        }
                        options.messages.splice(0, options.messages.length, ...retained);
                        retireDecisions(
                            sourceOrder.messageIds.slice(
                                0,
                                boundaryPosition + (preserveBoundary ? 0 : 1),
                            ),
                        );
                        outcome = { status: "applied" };
                    }
                }
            }
        } else {
            outcome = trimAtVisibleBoundary(true);
        }
    }
    if (
        prepared.m0RematerializedThisPass ||
        (options.isCacheBustingPass && !prepared.materializationContentionRetryExhausted)
    )
        clearInjectionCache(options.sessionId);
    return outcome;
}

/** Capture a complete persisted pair and its boundary before a fallible preflight. */
export function prepareCachedM0M1Replay(
    db: Database,
    sessionId: string,
): InjectM0M1Result | undefined {
    const row = readCachedM0M1Row(db, sessionId, true);
    if (!row?.cached_m0_bytes || !row.cached_m1_bytes) return undefined;
    const m0Bytes = toBuffer(row.cached_m0_bytes);
    const m1Text = toBuffer(row.cached_m1_bytes).toString("utf8");
    const mural = row.cached_m0_mural_data_url
        ? { enabled: true, supportsVision: true, dataUrl: row.cached_m0_mural_data_url }
        : undefined;
    const m0Text = mural
        ? m0Bytes.toString("utf8")
        : stripMemoryMuralBlock(m0Bytes.toString("utf8"));
    const preparedMessages: MessageLike[] = [];
    prependM0M1Messages(sessionId, preparedMessages, m0Text, m1Text, mural);
    return {
        injected: true,
        prependedMessageCount: 0,
        m0RematerializedThisPass: false,
        materializationContentionRetryExhausted: true,
        decision: { value: false, reason: "cache_hit" },
        m0Bytes,
        m1Text,
        preparedMessages,
        preparedTrimBoundaryId: row.cached_m0_last_baseline_end_message_id,
        preparedTrimBoundaryPartial: row.cached_trim_partial === 1,
    };
}

/**
 * The m[0]/m[1] messages a pass will put at the head of its request, so the
 * request can be sized before the postprocess phase injects them. Nothing is
 * persisted and `options.state` is left unchanged.
 *
 * A pass that folds (`folds`) re-renders m[0] from current state at its own
 * render budgets and resets m[1], so its head is rendered here the same way the
 * non-persisting fallback renders it, with the empty m[1] a fresh
 * materialization serves. So is the head of a session without a complete
 * persisted pair, which is about to render its first. Any other pass serves the
 * persisted pair; a history refresh later in the same pass may re-render m[1],
 * usually at a similar size.
 */
export function headMessagesForSizing(options: M0M1RenderOptions, folds = false): MessageLike[] {
    if (!folds) {
        const cached = prepareCachedM0M1Replay(options.db, options.sessionId);
        if (cached?.preparedMessages) return cached.preparedMessages;
    }
    // The fallback render records the mural it chose on the state it is given.
    const state: M0M1State = { ...options.state };
    const fresh = renderFreshM0NonPersisted({ ...options, state });
    const head: MessageLike[] = [];
    prependM0M1Messages(
        options.sessionId,
        head,
        fresh.m0Bytes.toString("utf8"),
        M1_EMPTY_PLACEHOLDER,
        state.cachedM0MuralDataUrl
            ? { enabled: true, supportsVision: true, dataUrl: state.cachedM0MuralDataUrl }
            : undefined,
    );
    return head;
}

/**
 * The messages a fold on this pass would keep raw: everything after the end of
 * the newest compartment that has an end id, the same cut the fold makes. When
 * that row is not in the array (the host already cut it away, or no compartment
 * has an end id), the whole array is returned. For counting only.
 */
export function rawTailAfterNewestCompartment(
    db: Database,
    sessionId: string,
    messages: readonly MessageLike[],
): readonly MessageLike[] {
    const boundary = newestCompartmentEndId(getCompartments(db, sessionId));
    if (!boundary) return messages;
    const index = findBoundaryIndex(sessionId, messages, boundary);
    if (index < 0) return messages;
    return messages.slice(index + (isPartialCompartmentEnd(db, sessionId, boundary) ? 0 : 1));
}

export function hasCompleteCachedM0M1(db: Database, sessionId: string): boolean {
    const row = db
        .prepare(
            `SELECT length(${sessionRenderCacheValueSql("cached_m0_bytes")}) > 0 AND length(${sessionRenderCacheValueSql("cached_m1_bytes")}) > 0 AS complete FROM session_meta WHERE session_id = ?`,
        )
        .get(sessionId) as { complete: number | null } | null;
    return row?.complete === 1;
}

export function injectM0M1(options: M0M1RenderOptions): InjectM0M1Result {
    const prepared = options.preparedPrefix;
    if (prepared?.servedPrefixRecord && options.messages) {
        const record = prepared.servedPrefixRecord;
        const problem = replayServedPrefix({
            messages: options.messages,
            record,
            stableId: (message) => message.info.id,
            isHead: isSyntheticPrefixHead,
            isSummary: (message) => message.info.summary === true,
            keepIdless: isHostRenderedSystemMessage,
        });
        if (problem) refuseServedPrefix(problem, options.sessionId);
        return {
            ...prepared,
            prependedMessageCount: record.head.length,
            prefixTrimStatus: "applied",
        };
    }
    if (prepared?.preparedMessages) {
        const head = prepared.preparedMessages;
        let prefixTrim: PrefixTrimOutcome = { status: "not-attempted" };
        if (options.messages) {
            prefixTrim = trimToPreparedPrefix(options, prepared);
            options.messages.unshift(...structuredClone(head));
        }
        return {
            ...prepared,
            prependedMessageCount: options.messages ? head.length : 0,
            prefixTrimStatus: prefixTrim.status,
            prefixTrimRefusal: prefixTrim.refusal,
        };
    }
    hydrateCachedM0Mural(options.db, options.sessionId, options.state);
    if (!options.workspaceIdentitySet && options.projectPath) {
        options = {
            ...options,
            workspaceIdentitySet: resolveWorkspaceIdentitySet(options.db, options.projectPath),
        };
    }
    const skipped: InjectM0M1Result = {
        injected: false,
        prependedMessageCount: 0,
        m0RematerializedThisPass: false,
        materializationContentionRetryExhausted: false,
        decision: { value: false, reason: "skipped" },
        m0Bytes: options.state.cachedM0Bytes,
        m1Text: null,
    };
    if (options.state.isSubagent && !options.compactionOff) return skipped;

    const completePairAtEntry =
        options.state.cachedM0Bytes != null && options.state.cachedM1Bytes != null;

    const decision = mustMaterialize({
        db: options.db,
        sessionId: options.sessionId,
        state: options.state,
        projectPath: options.projectPath,
        projectDirectory: options.projectDirectory,
        hardSignals: options.hardSignals,
        workspaceIdentitySet: options.workspaceIdentitySet,
        injectDocs: options.injectDocs,
        memoryEnabled: options.memoryEnabled,
        muralEnabled: options.muralEnabled,
        memoryInjectionBudgetTokens: options.memoryInjectionBudgetTokens,
        historyBudgetTokens: options.historyBudgetTokens,
        historyBudgetPolicyIdentity: options.historyBudgetPolicyIdentity,
    });
    let rematerialized = false;
    let contentionExhausted = false;
    let freshFallbackRenderedMemoryIds: number[] | null = null;
    let m1Render: RenderM1Result | null = null;

    if (decision.value) {
        try {
            const materialized = materializeWithRetry(options);
            applyMarkersToState(
                options.state,
                materialized.m0Bytes,
                materialized.snapshotMarkers,
                materialized.m1Bytes,
                materialized.renderedMemoryIds,
            );
            m1Render = {
                text: materialized.m1Text,
                memoryUpdateCount: 0,
                renderedMemoryIds: [],
                pressureTokens: 0,
            };
            rematerialized = true;
        } catch (error) {
            if (!(error instanceof MaterializeContentionError)) throw error;
            // A complete process-local pair is the prefix this pass previously
            // served. Never replace it with a sibling row written during preflight.
            // Partial state may recover from the preflight's immutable snapshot; only
            // direct callers without one need a single live row read, whose boundary
            // is retained with the same bytes.
            if (!options.allowFreshContentionFallback && !completePairAtEntry) {
                const captured = options.contentionFallbackPrefix;
                if (captured?.m0Bytes && captured.m1Text !== null) {
                    options.state.cachedM0Bytes = Buffer.from(captured.m0Bytes);
                    options.state.cachedM1Bytes = Buffer.from(captured.m1Text, "utf8");
                    options.state.cachedM0TrimBoundaryId = captured.preparedTrimBoundaryId ?? null;
                    options.state.cachedM0TrimBoundaryPartial =
                        captured.preparedTrimBoundaryPartial;
                } else {
                    const persisted = readCachedM0M1Row(options.db, options.sessionId, true);
                    if (persisted?.cached_m0_bytes && persisted.cached_m1_bytes) {
                        applyCachedRowToState(options.state, persisted);
                    }
                }
            }
            if (
                options.state.cachedM0Bytes &&
                options.state.cachedM1Bytes &&
                !options.allowFreshContentionFallback
            ) {
                // Preferred fallback: reuse the cached baseline. A sibling process
                // mutated state mid-materialization; serving the slightly stale
                // cached m[0]/m[1] pair this pass is correct and the next pass retries.
                // Require BOTH byte buffers: reusing m[0] alone would later hit
                // replayCachedM1 with no m[1] and throw RenderM1InvalidMarkersError
                // (which propagates out and drops injection entirely). The
                // partial-cache state (m[0] set, m[1] null) is reachable after a
                // prior fresh-fallback pass set in-memory m[0] without persisting
                // m[1]; in that case fall through to the fresh-render branch below,
                // which renders a complete m[0]/m[1] pair.
                contentionExhausted = true;
                options.state.snapshotMarkers =
                    options.state.snapshotMarkers ?? snapshotMarkersFromCachedM0(options.state);
                sessionLog(
                    options.sessionId,
                    `m[0] materialization contention exhausted after ${error.retries} retries; reusing cached m[0]/m[1]`,
                );
            } else {
                // No complete cached pair exists, or force/emergency explicitly
                // permits fresh recovery bytes. Both are known busts before the
                // reduction gates; the chosen pair is frozen for final delivery.
                const fresh = renderFreshM0NonPersisted(options);
                options.state.cachedM0Bytes = fresh.m0Bytes;
                options.state.snapshotMarkers = fresh.snapshotMarkers;
                freshFallbackRenderedMemoryIds = fresh.renderedMemoryIds;
                contentionExhausted = true;
                sessionLog(
                    options.sessionId,
                    `m[0] materialization contention exhausted after ${error.retries} retries with no cached fallback; rendered fresh non-persisted m[0]/m[1]`,
                );
            }
        }
    } else {
        options.state.snapshotMarkers =
            options.state.snapshotMarkers ?? snapshotMarkersFromCachedM0(options.state);
    }

    if (!options.state.cachedM0Bytes || !options.state.snapshotMarkers) {
        throw new RenderM1InvalidMarkersError(options.sessionId);
    }

    let m0Text = decodeM0Bytes(options.state.cachedM0Bytes) ?? M0_EMPTY_BODY;
    let m1Text: string;
    // Tokens of the freshly rendered m[1] without its <memory-updates> block; null
    // when this pass replays stored bytes.
    let m1PressureTokens: number | null = null;
    let m1Recomputed = m1Render !== null;
    let wrapupPublicationUnconfirmed: boolean | undefined;

    if (m1Render) {
        m1Text = m1Render.text;
    } else if (contentionExhausted && freshFallbackRenderedMemoryIds) {
        const freshM1 = renderM1WithMetadata(
            { ...options },
            options.state.snapshotMarkers,
            freshFallbackRenderedMemoryIds,
        );
        m1Text = freshM1.text;
        m1PressureTokens = freshM1.pressureTokens;
        m1Recomputed = true;
    } else if (contentionExhausted) {
        m1Text = replayCachedM1(options.state);
    } else if (options.isCacheBustingPass) {
        try {
            const refreshed = softRefreshCachedM1(options);
            m1Text = refreshed.text;
            m1PressureTokens = refreshed.pressureTokens;
            m1Recomputed = true;
            wrapupPublicationUnconfirmed = refreshed.wrapupPublicationUnconfirmed;
            m0Text = decodeM0Bytes(options.state.cachedM0Bytes) ?? M0_EMPTY_BODY;
        } catch (error) {
            if (!options.allowFreshContentionFallback) throw error;
            // Force recovery cannot depend on winning the soft-refresh write lock.
            const fresh = renderFreshM0NonPersisted(options);
            options.state.cachedM0Bytes = fresh.m0Bytes;
            options.state.snapshotMarkers = fresh.snapshotMarkers;
            freshFallbackRenderedMemoryIds = fresh.renderedMemoryIds;
            const delta = renderM1WithMetadata(
                options,
                fresh.snapshotMarkers,
                fresh.renderedMemoryIds,
            );
            m0Text = fresh.m0Bytes.toString("utf8");
            m1Text = delta.text;
            m1PressureTokens = delta.pressureTokens;
            m1Recomputed = true;
            contentionExhausted = true;
        }
    } else {
        m1Text = replayCachedM1(options.state);
    }

    // Pressure backstop refold: the "or we have to due to pressures" half of the
    // m[0]/m[1] contract. When NO HARD bust (system/tools/model change) has arrived
    // but the volatile m[1] delta has grown large, fold it into m[0] (re-run
    // decay, reset m[1]) so a marathon active session can't grow m[1] unbounded.
    // Runs only on cache-busting passes where m[1] was freshly recomputed; defer
    // passes replay persisted bytes and must never live-read/refold.
    //
    // Two independent triggers (either one folds), both measured on the m[1]
    // surface WITHOUT its <memory-updates> block:
    //   1. m[1]/m[0] SIZE RATIO — m[1] grew past 15% of the m[0] baseline. Gated
    //      by M0_DRIFT_RATIO_FLOOR so a tiny early m[0] (M0_EMPTY_BODY ~35 chars)
    //      doesn't make 15% trivially exceeded and refold every pass.
    //   2. m[1] ABSOLUTE CAP — when m[0] is small the ratio test is suppressed, so
    //      m[1] could otherwise grow without bound. Fold once m[1] alone exceeds a
    //      fixed share of the history budget, independent of m[0] size. estimateTokens
    //      here is fine: this whole branch is rare (cache-busting + m1Recomputed).
    // Memory corrections (agent fragments and stale-memory markers) render inside
    // their own allowance and are never the reason for a fold: a fold re-reads
    // current memory rows and would publish automated edits early. The old
    // "more than 40 corrections" trigger is gone for the same reason.
    const m1AbsoluteBudget =
        (options.historyBudgetTokens ?? DEFAULT_HISTORY_BUDGET_TOKENS) * M1_ABSOLUTE_CAP_RATIO;
    // Token counts (NOT char lengths): the documented intent is "m[1] exceeds
    // ~15% of m[0] tokens". XML-heavy / non-Latin content makes char length
    // diverge sharply from token count, so the ratio must compare tokens on both
    // sides. Computed once; this branch is rare (cache-busting + m1Recomputed).
    let driftNeedsRefold = false;
    if (
        !rematerialized &&
        !contentionExhausted &&
        m1Recomputed &&
        options.isCacheBustingPass &&
        !options.skipPressureRefold
    ) {
        const m1Tokens =
            m1PressureTokens ?? (m1Text === M1_EMPTY_PLACEHOLDER ? 0 : estimateTokens(m1Text));
        if (m1Tokens > 0) {
            driftNeedsRefold = m1Tokens > m1AbsoluteBudget;
            if (!driftNeedsRefold) {
                const m0Tokens = estimateTokens(m0Text);
                driftNeedsRefold =
                    m0Tokens >= M0_DRIFT_RATIO_FLOOR_TOKENS && m1Tokens > m0Tokens * M1_DRIFT_RATIO;
            }
        }
    }
    if (driftNeedsRefold) {
        try {
            const refolded = materializeWithRetry(options);
            applyMarkersToState(
                options.state,
                refolded.m0Bytes,
                refolded.snapshotMarkers,
                refolded.m1Bytes,
                refolded.renderedMemoryIds,
            );
            rematerialized = true;
            m0Text = decodeM0Bytes(options.state.cachedM0Bytes) ?? M0_EMPTY_BODY;
            m1Text = refolded.m1Text;
            wrapupPublicationUnconfirmed = undefined;
        } catch (error) {
            // Contention during the drift refold is non-fatal: keep the current
            // (un-refolded) m[0]/m[1]; the next pass retries the fold.
            if (!(error instanceof MaterializeContentionError)) throw error;
        }
    }

    // Legacy rows can contain the marker without the new persisted image. Omitting
    // an image part already changes provider-visible multipart bytes, so also remove
    // the now-false textual reference rather than claiming an image follows.
    if (!options.state.cachedM0MuralDataUrl) {
        m0Text = stripMemoryMuralBlock(m0Text);
    }

    const freshContentionFallback = contentionExhausted && freshFallbackRenderedMemoryIds !== null;
    const persistedBoundary =
        !options.compactionOff &&
        !freshContentionFallback &&
        !contentionExhausted &&
        options.state.cachedM0TrimBoundaryId === undefined
            ? readCachedBaselineState(options.db, options.sessionId)
            : undefined;
    const preparedTrimBoundaryId = options.compactionOff
        ? null
        : freshContentionFallback
          ? ((
                options.db
                    .prepare(
                        "SELECT end_message_id FROM compartments WHERE session_id = ? AND sequence <= ? ORDER BY sequence DESC LIMIT 1",
                    )
                    .get(options.sessionId, options.state.snapshotMarkers.maxCompartmentSeq) as {
                    end_message_id: string;
                } | null
            )?.end_message_id ?? null)
          : options.state.cachedM0TrimBoundaryId !== undefined
            ? options.state.cachedM0TrimBoundaryId
            : contentionExhausted
              ? (options.contentionFallbackPrefix?.preparedTrimBoundaryId ?? null)
              : (persistedBoundary?.boundary ?? null);
    // A rendered summary can be installed later in the pass. Carry its trim
    // decision so replacing a compartment meanwhile cannot remove a suffix
    // that the prepared summary did not cover.
    const preparedTrimBoundaryPartial = preparedTrimBoundaryId
        ? freshContentionFallback
            ? isPartialCompartmentEnd(options.db, options.sessionId, preparedTrimBoundaryId)
            : (options.state.cachedM0TrimBoundaryPartial ??
              persistedBoundary?.partial ??
              options.contentionFallbackPrefix?.preparedTrimBoundaryPartial ??
              true)
        : false;
    // Search visibility follows the pair actually served: a fresh, non-persisted
    // recovery pair is remembered in-process; any persisted pair clears it.
    if (contentionExhausted && freshFallbackRenderedMemoryIds !== null)
        recordServedRecoveryTexts(options.sessionId, [m0Text, m1Text]);
    else clearServedRecoveryTexts(options.sessionId);
    const preparedMessages: MessageLike[] = [];
    const muralForWire = options.state.cachedM0MuralDataUrl
        ? {
              enabled: true,
              supportsVision: true,
              dataUrl: options.state.cachedM0MuralDataUrl,
              contentHash: options.state.cachedM0MuralHash ?? undefined,
          }
        : undefined;
    let prependedMessageCount = prependM0M1Messages(
        options.sessionId,
        preparedMessages,
        m0Text,
        m1Text,
        muralForWire,
    );
    let prefixTrim: PrefixTrimOutcome = { status: "not-attempted" };
    if (options.messages) {
        prefixTrim = trimToPreparedPrefix(options, {
            m0RematerializedThisPass: rematerialized,
            materializationContentionRetryExhausted: contentionExhausted,
            preparedTrimBoundaryId,
            preparedTrimBoundaryPartial,
        });
        options.messages.unshift(...structuredClone(preparedMessages));
    } else prependedMessageCount = 0;

    return {
        injected: true,
        prependedMessageCount,
        m0RematerializedThisPass: rematerialized,
        materializationContentionRetryExhausted: contentionExhausted,
        wrapupPublicationUnconfirmed,
        decision,
        m1Refreshed: m1Recomputed && !contentionExhausted,
        m0Bytes: options.state.cachedM0Bytes,
        m1Text,
        preparedMessages,
        preparedTrimBoundaryId,
        preparedTrimBoundaryPartial,
        prefixTrimStatus: prefixTrim.status,
        ...(prefixTrim.refusal ? { prefixTrimRefusal: prefixTrim.refusal } : {}),
    };
}
