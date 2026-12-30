import type { ProtectedTokensTierOverrides } from "../../config/project-security";
import { getLastCompartmentEndMessage } from "../../features/magic-context/compartment-storage";
import { observeSessionProjectBinding } from "../../features/magic-context/memory/project-binding-notice";
import {
    resolveProjectIdentityForSession,
    takeDubiousOwnershipProjectIdentityWarning,
} from "../../features/magic-context/memory/project-identity";
import {
    type MessageReconciliationSource,
    scheduleReconciliation,
} from "../../features/magic-context/message-index-async";
import { isPrefixBoundThinkingModel } from "../../features/magic-context/overflow-detection";
import { getProtectionWindowForSession } from "../../features/magic-context/protection-window";
import type { RequestToolsFingerprint } from "../../features/magic-context/request-tool-definitions";
import type { Scheduler } from "../../features/magic-context/scheduler";
import { computeHardCacheExpired } from "../../features/magic-context/scheduler";
import { resolveSessionCacheTtl } from "../../features/magic-context/session-cache-ttl";
import { sessionDecisionCalibration } from "../../features/magic-context/session-decision-calibration";
import { hasRecordedSessionProjectIdentity } from "../../features/magic-context/session-project-storage";
import {
    type ContextDatabase,
    deriveTagLoadFloor,
    getActiveTagsBySession,
    getActiveTagTokenTotalsByMessage,
    getDroppedTagsByNumbers,
    getMaxDroppedTagNumber,
    getMaxTagNumberBySession,
    getOrCreateSessionMeta,
    updateSessionMeta,
} from "../../features/magic-context/storage";
import { recordHostInstructionDecisions } from "../../features/magic-context/storage-host-instruction-retention";
import {
    addMergedReasoningStrippedIds,
    bindingRecoveryAwaitingClear,
    casChannel2NudgeState,
    clearDetectedContextLimit,
    clearEmergencyDropSample,
    clearEmergencyRecovery,
    clearHistorianFailureState,
    clearPersistedReasoningWatermark,
    clearThinkingBindingRecoveryIf,
    type EmergencyRecoveryOrigin,
    getChannel1NudgeState,
    getChannel2NudgeState,
    getEmergencyInputSample,
    getImageBudgetRefusedInput,
    getLastNudgeUndropped,
    getMergedReasoningStrippedIds,
    getOverflowState,
    getPersistedCompactionMarkerState,
    loadTransformPassStateSnapshot,
    noteBindingRecoveryAwaitingClear,
    recordOverflowDetected,
    resetProtectedTailNoEligibleHead,
    resolveEpochFloorForPass,
    retryBindingRecoveryClear,
} from "../../features/magic-context/storage-meta-persisted";
import { isTagOwnerSummaryReady } from "../../features/magic-context/storage-tags";
import {
    passSawForeignRaise,
    recordServedRewriteEpoch,
    takeHeadWriteRaise,
} from "../../features/magic-context/storage-unserved-rewrite";
import type { CoordinateGeneration } from "../../features/magic-context/store-generation-rebase";
import {
    readCoordinateGeneration,
    rebaseSessionCoordinatesAsync,
} from "../../features/magic-context/store-generation-rebase";
import type { Tagger } from "../../features/magic-context/tagger";
import { observeTemporalDecisions } from "../../features/magic-context/temporal-decisions";
import { getExactSessionToolDefinitionTokens } from "../../features/magic-context/tool-definition-tokens";
import {
    clearOpenCodePendingTransformDecision,
    normalizeMaterializeReason,
    noteOpenCodeUnbustedPass,
    recordPendingTransformDecision,
} from "../../features/magic-context/transform-decision-log";
import type { ContextUsage, SessionMeta } from "../../features/magic-context/types";
import type { PluginContext } from "../../plugin/types";
import { BoundedSessionMap } from "../../shared/bounded-session-map";
import { getErrorMessage } from "../../shared/error-message";
import { getHarness } from "../../shared/harness";
import { piModelRefToCanonical } from "../../shared/harness-provider-map";
import { sessionLog } from "../../shared/logger";
import type { ModelInput } from "../../shared/model-resolution";
import { getSdkContextLimit, logCatalogModelLimitIssues } from "../../shared/models-dev-cache";
import type { PromptSurfaceConfig } from "../../shared/prompt-surface";
import type { PromptSurfaceRuntime } from "../../shared/prompt-surface-runtime";
import { isTransientSqliteError, withoutSqliteTransformPass } from "../../shared/sqlite";
import { canConsumeDeferredOnThisPass } from "./cache-busting-signals";
import type { CavemanWordRules } from "./caveman";
import { replayCavemanCompression } from "./caveman-cleanup";
import { commitCompactionModeRecord, reconcileCompactionMode } from "./compaction-off-transition";
import {
    type ActiveCompartmentRun,
    getActiveCompartmentRun,
    startCompartmentAgent,
} from "./compartment-runner";
import {
    BLOCK_UNTIL_DONE_PERCENTAGE,
    buildTriggerInMemoryTail,
    checkCompartmentTrigger,
    getProactiveCompartmentTriggerPercentage,
} from "./compartment-trigger";
import { recordCompartmentTriggerError } from "./compartment-trigger-error";
import {
    type CtxReduceAvailabilityVerdict,
    primeCtxReduceSpawnPermission,
    resolveCtxReduceAvailabilityFromMessages,
    resolveTodowriteAvailabilityFromMessages,
    spawnAgentFromMessages,
    type ToolAvailabilityVerdict,
} from "./ctx-reduce-availability";
import {
    decideChannel1,
    evaluateChannel2,
    formatChannel1Evaluation,
    formatChannel2Evaluation,
} from "./ctx-reduce-nudge";
import { DegradedPassRefusalError, degradedPassError } from "./degraded-pass-refusal";
import { deriveTriggerBudget } from "./derive-budgets";
import { clearDiagnosticLogState, diagnosticStateChanged } from "./diagnostic-log-state";
import type { EmergencyWireProjection } from "./emergency-drop";
import { contextRefusalError, EmergencyFailClosedError } from "./emergency-fail-closed";
import {
    escalationBands,
    resolveContextWindowGeometry,
    resolveExecuteThreshold,
    resolveExecuteThresholdDetail,
    resolveModelKey,
    resolveTrustedContextLimit,
} from "./event-resolvers";
import { maintainExecuteFloorMark } from "./execute-reclaim";
import { omitIncompleteFileTokenTotals } from "./file-token-coverage";
import { createFinalWireIncompleteLogger } from "./final-wire-completeness";
import {
    createFinalWireUsageTracker,
    describeFinalWireTail,
    estimateFinalWireInputTokens,
    estimateMessageTokens,
    type FinalWireTokenEstimate,
    type FinalWireTokenEstimateInput,
} from "./final-wire-token-estimate";
import type { ForeignTextParts } from "./foreign-text-parts";
import {
    isHistorianDrainBudgetSpent,
    reportProviderRecoveryDrainSkip,
} from "./historian-drain-gate";
import { readHistorianFailureStreak } from "./historian-failure-report";
import {
    forgetHistoryBoundaryRecovery,
    historyBoundaryRecoveryStateKey,
    inputMessagesKey,
    isHistoryBoundaryRecoveryExhausted,
    markHistoryBoundaryRecoveryExhausted,
} from "./history-boundary-recovery";
import type { LiveModelBySession } from "./hook-handlers";
import { forgetHostCheckpointPass, revertHostCheckpointPass } from "./host-checkpoint-ride";
import type { HostRowReclaim } from "./host-served-rows";
import {
    cloneWithHiddenInfo,
    hostOriginNoteReplayID,
    takeCoveredInstructionRows,
} from "./host-served-rows";
import {
    capturePrefixTrimSourceOrder,
    findHostCompactionWindow,
    type HostCompactionWindow,
    hasCompleteCachedM0M1,
    type M0HardSignals,
    type M0M1State,
    mustMaterialize,
    type PreparedCompartmentInjection,
    prepareCompartmentInjection,
    type RestoredBoundaryDiagnostic,
    rawTailAfterNewestCompartment,
    selectHiddenMessagesAtCompactionSeam,
} from "./inject-compartments";
import {
    hasActiveAnthropicThinkingTurn,
    latestAssistantTurnMessages,
} from "./latest-assistant-turn";
import {
    captureLatestTurnOriginals,
    LATEST_TURN_THINKING_REMOVED_REASON,
    prepareLatestThinkingRecovery,
    restoredTurnMessages,
} from "./latest-thinking-recovery";
import { currentLkgRequestIdentity } from "./lkg-measured-request";
import { loadPersistedLkgSlot, saveLkgSlotToDb } from "./lkg-persist";
import {
    dirtyLkgRecoveryRevision,
    invalidateCleanLkgRecoveryFence,
    ownsLkgDirtyFence,
} from "./lkg-recovery-fence";
import {
    lkgDirtyRevision,
    noteLkgHealthyPrefix,
    noteUncertifiedNormalLkg,
    persistLkgUntaggedInputIds,
    readLkgRecoveryPrefix,
    readPersistedLkgUntaggedInputIds,
} from "./lkg-recovery-prefix";
import { captureLkgSlot, createLkgEntryProjector, resolveLkgModelKeys } from "./lkg-replay";
import {
    beginLkgPass,
    dropSlot,
    getInMemorySlot,
    getInMemorySlotIdentity,
    holdLkgCaptureGeneration,
    type LkgSlot,
    lkgInputIdentity,
} from "./lkg-slot";
import { createLocalWireReadings } from "./local-wire-reading";
import { onNoteTrigger } from "./note-nudger";
import { logNudgeEvaluation } from "./nudge-evaluation-log";
import {
    createPassOutcome,
    degradationChangesRequest,
    type PassDegradationKind,
    type PassDegradationSite,
} from "./pass-outcome";
import {
    createPendingDropEligibilityCache,
    pendingDropEligibilityKey,
} from "./pending-drop-eligibility";
import {
    hasExplicitRefreshRequest,
    requestPendingMaterialization,
} from "./pending-materialization";
import {
    type PricedPassPlan,
    type PricedPassPlanInput,
    type PricedPassSizingInput,
    planPricedPass,
    protectedThinkingMessagesForSizing,
    sameSizingPlan,
    servedRequestForSizing,
    WIDEST_PRICED_PASS_PLAN,
} from "./priced-pass-sizing";
import { prepareStructuralSentinelChoices } from "./project-structural-sentinels";
import {
    createDefaultBoundarySnapshotForTests,
    hasRunnableCompartmentWindow,
    type ProtectedTailBoundarySnapshot,
    RECOVERY_NO_HEAD_LIMIT,
    recordHighPressureNoEligibleHead,
    resolveOpenCodeProtectedTailBoundary,
} from "./protected-tail-boundary";
import { noteServedRecoveryForOverflowHint } from "./provider-overflow-notice";
import { takeProviderRefusedInputTokens } from "./provider-refusal-count";
import { noteTransformPassForExactOrdinalReads } from "./raw-exact-ordinal-read";
import { prepareRawSessionOrdinals, readRawSessionMessages } from "./read-session-chunk";
import { findLastAssistantModelFromOpenCodeDb } from "./read-session-db";
import { estimateTokens } from "./read-session-formatting";
import { extractInMemoryMessageViews } from "./read-session-raw";
import {
    projectOpencodeReasoningBudgetCutoff,
    resolveKeepReasoningTokens,
} from "./reasoning-budget";
import {
    type RecoveryFitProjection,
    type RecoveryServedRequest,
    recoveryAdmissionLimitTokens,
    recoveryLineTokens,
    recoveryRefusalNotice,
} from "./recovery-fit";
import { releaseRecoveryPrefix, snapshotRecoveryMessages } from "./release-recovery-prefix";
import { createM0RenderOptions } from "./render-options";
import { evaluateRequestToolsRelease, type RequestToolsRelease } from "./request-tools-release";
import { forceBandConfirmed, heuristicsAlreadyRanThisTurn } from "./routine-cleanup-decision";
import { createRustModeTransform, type RustModeModuleClient } from "./rust-mode-transform";
import { sendStatusNotification } from "./send-session-notification";
import { isAnthropicFamilyRoute, modelAcceptsEmptyContent } from "./sentinel";
import { takeSignedThinkingFitSnapshot } from "./signed-thinking-fit-snapshot";
import {
    decideSignedThinkingHold,
    readingEndsHold,
    type SignedThinkingHoldDecision,
} from "./signed-thinking-hold";
import {
    replayClearedReasoning,
    replayStrippedInlineThinking,
    snapshotTrailingBlankSourceDecisions,
    stripClearedReasoning,
} from "./strip-content";
import { deferDeliveredSystemRefresh, recordHeldHeadForRequest } from "./system-prompt-delivery";
import { prewarmTagOwners, waitForTagOwners } from "./tag-owner-warmup";
import { collectTemporalCandidates, injectTemporalMarkers } from "./temporal-awareness";
import { readServedTemporalDecisions } from "./temporal-served-projection";
import { createPreAdoptionToolSweepResolver, useScopedToolSweep } from "./tool-sweep-policy";
import {
    historianJoinFailClosedMessage,
    runCompartmentPhase,
    trustedFinalRequestFits,
} from "./transform-compartment-phase";
import {
    contextUsagePassSnapshot,
    firstPassExecuteReading,
    loadContextUsage,
    recordUsageRefusal,
    resolveSchedulerDecision,
    resolveUnknownUsageFromWireEstimate,
    savedProviderReadingForPass,
    shouldResetRefusedUsage,
} from "./transform-context-state";
import { findLastUserMessageId, findSessionId } from "./transform-message-helpers";
import {
    applyFlushedStatuses,
    hasRecentAssistantCommit,
    type MessageLike,
    stripStructuralNoise,
    type TagTarget,
    tagMessages,
} from "./transform-operations";
import {
    abortSessionFailClosed,
    type CompactionMarkerStrategy,
    clearRustModeBoundaryRecord,
    defaultCompactionMarkerStrategy,
    evaluateEmergencyFailClosed,
    runPostTransformPhase,
    servesThinkingBlock,
} from "./transform-postprocess-phase";
import { logTransformTiming, withTransformTimingSummary } from "./transform-stage-logger";
import {
    appendedTailMayExceedWindow,
    isClearlyOverWindow,
    UnmanagedOverWindowError,
} from "./unmanaged-over-window";
import {
    type HistoryBoundaryRefusalRemedy,
    historyBoundaryRefusalCause,
    storedHistoryBoundaryPresence,
    UnresolvedHistoryBoundaryError,
} from "./unresolved-history-boundary";

export { EmergencyFailClosedError } from "./emergency-fail-closed";

// Per-session message token cache. Keyed by message ID, value is the token
// contribution of that message split into conversation (text/reasoning/images)
// and tool call (tool_use/tool_result/tool/tool-invocation) buckets.
//
// Messages are append-only once streaming completes, so the cached value is
// stable across transform passes. Cleared on session.deleted and entries are
// invalidated on message.removed via clearMessageTokensCache().
//
/**
 * Runs one statement that follows the capture of a pass's request as the last
 * good one. From that point the request is decided: a refusal would leave the
 * wrapper holding the refused pass's output as the request to replay, so every
 * later statement is best effort. A failure is logged under the statement's
 * name, and the pass goes on with the next statement.
 */
function afterCapture<T>(sessionId: string, statement: string, run: () => T): T | undefined {
    try {
        return run();
    } catch (error) {
        sessionLog(
            sessionId,
            `${statement} failed after the request was decided; serving the pass:`,
            error,
        );
        return undefined;
    }
}

// Bounded LRU on the outer key: sessions that are never explicitly deleted
// (crashed OpenCode, archived but not deleted sessions, sessions outliving
// the plugin process's interest) would otherwise leak their inner Maps
// forever. 100 sessions is generously above any realistic active working
// set — evicted entries are recomputed lazily on the next transform pass.
const MESSAGE_TOKENS_CACHE_MAX = 100;
const messageTokensBySession = new BoundedSessionMap<
    Map<string, { conversation: number; toolCall: number }>
>(MESSAGE_TOKENS_CACHE_MAX);

function getMessageTokensCache(
    sessionId: string,
): Map<string, { conversation: number; toolCall: number }> {
    let cache = messageTokensBySession.get(sessionId);
    if (!cache) {
        cache = new Map();
        messageTokensBySession.set(sessionId, cache);
    }
    return cache;
}

function maybeSendProjectIdentityWarning(
    deps: TransformDeps,
    sessionId: string,
    directory: string,
    notificationParams: import("./send-session-notification").NotificationParams,
): void {
    if (!deps.client) return;
    const warning = takeDubiousOwnershipProjectIdentityWarning(directory);
    if (!warning) return;
    void withoutSqliteTransformPass(() =>
        sendStatusNotification(deps.client, sessionId, warning, notificationParams),
    ).catch((error) => {
        sessionLog(
            sessionId,
            `project identity warning delivery failed: ${error instanceof Error ? error.message : String(error)}`,
        );
    });
}

export function clearMessageTokensCache(sessionId: string, messageId?: string): void {
    if (messageId === undefined) {
        messageTokensBySession.delete(sessionId);
        return;
    }
    const cache = messageTokensBySession.get(sessionId);
    if (cache) cache.delete(messageId);
}

// Hot-path guard: the session→project ownership binding is immutable per session,
// so the DB upsert+repair only needs to run when the resolved identity first
// appears (or changes) for a session in this process — not on every transform
// pass. Bounded so crashed/abandoned sessions can't leak the guard forever.
const recordedSessionProjectIdentity = new BoundedSessionMap<string>(MESSAGE_TOKENS_CACHE_MAX);

// Summary id of the native host compaction last logged per session, so the
// window head is reported once per compaction rather than on every pass.
const hostCompactionLoggedBySession = new BoundedSessionMap<string>(MESSAGE_TOKENS_CACHE_MAX);

// Tagger / trigger load-scoping floor (OpenCode only). Several hot-path reads
// preload an in-memory map or aggregate over a session's tags; on a large/old
// session that is the full tag history (100K+ rows): the tagger's content-key
// map (~32ms), the boundary's stored-token map (~52ms), the trigger pre-gate's
// upper-bound sum (~37ms). The wire passed to the transform is the
// post-compaction-boundary tail (m[0]/m[1] are prepended LATER, in postprocess),
// and tag_number is monotonic with message order, so the front of the wire holds
// the lowest tags — everything below is compacted-away history not in the wire.
// We derive one floor per pass and scope every such read to `tag_number >= floor`.
//
// `deriveTagLoadFloor` takes the MIN over the first K id-bearing messages, NOT
// the first one's tag: a tagged leading compaction-summary has a RECENTLY-assigned
// (high) tag despite sitting at the front, so the first message's tag could wrongly
// exclude the genuinely-oldest message behind it. A small margin is subtracted —
// a LOWER floor only ever loads MORE (strictly safe; never excludes an in-wire
// tag) and absorbs near-boundary tool-result straddles and minor id reordering.
// Deriving live every pass (not memoized) is ~K×2.8µs and is inherently
// revert-safe: it tracks the actual post-cleanup wire with no stored state to go
// stale. Returns 0 (today's full load) when nothing is tagged yet.
function activeAgentFromMessages(messages: readonly MessageLike[]): string | undefined {
    for (let index = messages.length - 1; index >= 0; index -= 1) {
        const info = messages[index]?.info as { role?: unknown; agent?: unknown } | undefined;
        if (info?.role !== "user") continue;
        return typeof info.agent === "string" && info.agent.length > 0 ? info.agent : undefined;
    }
    return undefined;
}

function deriveTaggerLoadFloor(
    messages: MessageLike[],
    sessionId: string,
    db: ContextDatabase,
): number {
    return deriveTagLoadFloor(
        db,
        sessionId,
        (function* () {
            for (const message of messages) yield message.info?.id;
        })(),
    );
}

/**
 * Test-only accessor that returns (and lazily creates) the per-session token
 * cache map so tests can seed and inspect entries without running the full
 * transform pipeline. Not exported from any barrel.
 */
export function __getMessageTokensCacheForTest(
    sessionId: string,
): Map<string, { conversation: number; toolCall: number }> {
    return getMessageTokensCache(sessionId);
}

export { computeHardCacheExpired } from "../../features/magic-context/scheduler";

/**
 * Extract the provider/model from the last assistant message in the array.
 * Used for early model-change detection before loadContextUsage.
 */
function findLastAssistantModel(
    messages: MessageLike[],
): { providerID: string; modelID: string } | null {
    for (let i = messages.length - 1; i >= 0; i--) {
        // OpenCode message objects have providerID/modelID under info, though
        // our narrow MessageInfo type doesn't declare them.
        const info = messages[i].info as {
            role?: string;
            providerID?: string;
            modelID?: string;
        };
        if (info.role === "assistant" && info.providerID && info.modelID) {
            return { providerID: info.providerID, modelID: info.modelID };
        }
    }
    return null;
}

/**
 * Extract the selected model from the newest USER message in the array. This is
 * the model the outgoing request will ACTUALLY go to: OpenCode's loop resolves
 * the request model from `lastUser.model` (verified with the OpenCode
 * maintainer). On a mid-session model switch, the array ends with
 * `[..., OLD-model assistant, NEW user message]` (the new model has not
 * produced an assistant message yet), so the last ASSISTANT still carries the
 * OLD model while the newest USER carries the NEW one. Preferring this over the
 * last-assistant model is what stops the model-change detector from false-firing
 * on the switching turn.
 *
 * Note the role asymmetry in OpenCode's schema: user messages nest the model
 * under `info.model.{providerID,modelID}`, whereas assistant messages carry it
 * flat as `info.providerID`/`info.modelID`.
 */
function findNewestUserModel(
    messages: MessageLike[],
): { providerID: string; modelID: string } | null {
    for (let i = messages.length - 1; i >= 0; i--) {
        const info = messages[i].info as {
            role?: string;
            model?: { providerID?: string; modelID?: string };
        };
        if (info.role !== "user") continue;
        // The NEWEST (last) user message is the one OpenCode resolves the
        // outgoing request model from (`lastUser.model`). Return its model, or
        // null if it carries none (do NOT keep scanning to an OLDER user, whose
        // model is not what this request goes to). A null return lets the caller
        // fall back to the last-assistant model.
        if (info.model?.providerID && info.model.modelID) {
            return { providerID: info.model.providerID, modelID: info.model.modelID };
        }
        return null;
    }
    return null;
}

export const EMERGENCY_REFUSAL_NOTICE = "Context full — /ctx-flush or /clear to continue.";

export type HostRefusalNotice = (
    client: PluginContext["client"] | undefined,
    sessionId: string,
    message: string,
    notificationParams: import("./send-session-notification").NotificationParams,
) => Promise<void>;

export async function sendEmergencyRefusalNotice(
    client: PluginContext["client"] | undefined,
    sessionId: string,
    message: string,
    notificationParams: import("./send-session-notification").NotificationParams,
): Promise<void> {
    if (!client) throw new Error("OpenCode client is unavailable");
    const notification = await sendStatusNotification(
        client,
        sessionId,
        message,
        notificationParams,
    );
    if (notification !== "sent" && notification !== "queued") {
        throw new Error(`Emergency recovery notification was ${notification}`);
    }
}

export interface TransformDeps {
    cacheTtlConfig?: import("../../shared/model-cache-ttl").CacheTtlConfig;
    cacheTtlConfigured?: boolean;
    sampleCacheTtlConfig?: () => {
        cache_ttl: import("../../shared/model-cache-ttl").CacheTtlConfig;
        cacheTtlConfigured?: boolean;
    };
    hiddenCompletionExecutor?: import("./compartment-runner-types").HiddenCompletionExecutor;
    isHistorianInstanceDisposed?: () => boolean;
    historianDisposalSignal?: AbortSignal;
    trackLastGoodForDispose?: boolean;
    /** Host marker lifecycle; omission preserves OpenCode 1 marker writes and replay. */
    compactionMarkerStrategy?: CompactionMarkerStrategy & {
        setPending?: typeof import("../../features/magic-context/storage").setPendingCompactionMarkerState;
        publish?: typeof import("./compaction-marker-manager").updateCompactionMarkerAfterPublication;
    };
    /** Host storage and cancellation adapters; omitted callbacks retain OpenCode 1 behavior. */
    hostRawMessages?: (sessionId: string) => ReturnType<typeof readRawSessionMessages>;
    hostMessageReconciliationSource?: MessageReconciliationSource;
    /**
     * Resolves once canonical ordinal counts of the session no longer scan it
     * on this thread (false when the off-thread warm-up failed).
     */
    hostPrepareRawOrdinals?: (sessionId: string) => Promise<boolean>;
    hostProtectedTailBoundary?: typeof resolveOpenCodeProtectedTailBoundary;
    hostModelFallback?: typeof findLastAssistantModelFromOpenCodeDb;
    hostRefusalNotice?: HostRefusalNotice;
    hostProjectBindingNotice?: (sessionId: string, text: string) => void;
    hostRefuse?: typeof abortSessionFailClosed;
    tagger: Tagger;
    /**
     * OpenCode 1 only: find the text parts another plugin appended to stored
     * messages, on the array the host handed to the hook. Unset on hosts whose
     * parts carry no ids (OpenCode 2), where an id-less part may be stored text.
     */
    collectForeignTextParts?: (messages: MessageLike[]) => ForeignTextParts | undefined;
    scheduler: Scheduler;
    contextUsageMap: Map<
        string,
        {
            usage: ContextUsage;
            updatedAt: number;
            lastResponseTime?: number;
            hasUsageTokens?: boolean;
        }
    >;
    db: ContextDatabase;
    /**
     * Channel 1 (ctx_reduce tool-output nudge) per-session metric baseline,
     * refreshed at the end of each transform pass where ctx_reduce is callable
     * and read in tool.execute.after.
     */
    channel1StateBySession?: Map<string, import("./ctx-reduce-nudge").Channel1State>;
    /** Module-authored Channel 2 text held until the terminal `message.updated` event, when the host delivers the pending nudge. */
    channel2DirectiveTextBySession?: Map<string, string>;
    /** Direct absolute override for callers that do not load tiered config. */
    protectedTokens?: number;
    /** User/project values retained until the pass supplies usableSoft geometry. */
    protectedTokenTierOverrides?: ProtectedTokensTierOverrides;
    /**
     * ctx_reduce visibility is resolved per session from the session's tool
     * allow-list. Tag DB rows are still maintained when the tool is unavailable,
     * but §N§ prefixes and nudges are suppressed. See tag-messages.ts for the gate.
     */
    /** Smart-drops (experimental, default off): also reclaim tool output that a
     *  later call supersedes, on top of the age-based auto-drop. Off → messages
     *  sent to the model are byte-identical to the age-based-only behavior. */
    smartDrops?: boolean;
    protectedTools?: Readonly<Record<string, number>>;
    keepReasoningTokens?: number | Record<string, number>;
    /** Deprecated caller input. Ignored; retained for old integrations. */
    clearReasoningAge?: number;
    /** Commit-cluster historian trigger config (`commit_cluster_trigger`). */
    commitClusterTrigger?: { enabled: boolean; min_clusters: number };
    /**
     * One-shot signal that `<session-history>` injection cache is stale and
     * `prepareCompartmentInjection` should rebuild on this pass. Drained
     * after the rebuild so subsequent defer passes hit the fresh cache.
     * See Oracle review 2026-04-26 for the three-set split rationale.
     */
    historyRefreshSessions: Set<string>;
    deferredHistoryRefreshSessions?: Set<string>;
    /**
     * Persistent signal that pending ops + heuristics need to materialize.
     * Survives across defer passes when `compartmentRunning` blocks the
     * heuristic pass. Drained only after `shouldRunHeuristics` succeeds.
     */
    pendingMaterializationSessions: Set<string>;
    deferredMaterializationSessions?: Set<string>;
    /** Live OpenCode reasoning variant, forwarded only as a provider-cache identity signal. */
    variantBySession?: Map<string, string | undefined>;
    lastHeuristicsTurnId: Map<string, string>;
    commitSeenLastPass?: Map<string, boolean>;
    client?: PluginContext["client"];
    directory?: string;
    /** Whether user-level configuration lets this session use the canonical home directory as its project. */
    allowHomeProject?: boolean;
    memoryConfig?: {
        enabled: boolean;
        injectionBudgetTokens: number;
        /** When true, historian/recomp auto-promote eligible session facts
         *  to project memories. When false, promotion is skipped — agents can
         *  still write memories explicitly via `ctx_memory write`. Issue #44. */
        autoPromote: boolean;
    };
    /** Defaults true. When false, m[0] omits the <project-docs> block and docs hash. */
    injectDocs?: boolean;
    ensureProjectRegistered?: (directory: string, db: ContextDatabase) => Promise<void>;
    /**
     * Returns the historian chunk budget. Called at each historian spawn site
     * so the value is always derived from current config — keeping hook,
     * RPC, and TUI trigger paths consistent and honoring runtime config changes.
     * Optional for tests; production (hook.ts) always provides it.
     */
    getHistorianChunkTokens?: () => number;
    historyBudgetPercentage?: number;
    executeThresholdPercentage?: number | { default: number; [modelKey: string]: number };
    executeThresholdTokens?: { default?: number; [modelKey: string]: number | undefined };
    /** User-level output language for historian prose; undefined keeps the model's mirroring behavior. */
    language?: string;
    historianTimeoutMs?: number;
    /** Active OpenCode historian entry, including its outbound request variant. */
    historianModel?: ModelInput;
    historianContextLimit?: number;
    historianMaxOutputTokens?: number;
    /** Resolved fallback chain for historian-family calls. */
    fallbackModels?: readonly ModelInput[];
    resolveHistorianRun?: () => {
        model?: ModelInput;
        fallbackModels: readonly ModelInput[];
        contextLimit?: number;
        maxOutputTokens?: number;
        timeoutMs: number;
        twoPass: boolean;
        expandTools?: Record<string, string | false>;
        autoPromote: boolean;
        userMemoriesEnabled: boolean;
        /** False when the dreamer is not runnable; see userObservationsRequested(). */
        userObservationsRequested?: boolean;
        commitClusterTrigger?: { enabled: boolean; min_clusters: number };
        toastDurationMs?: number;
        chunkTokens: number;
    };
    /** False when historian.disable=true, blocking historian-backed child agents. */
    historianRunnable?: boolean;
    /**
     * Which side runs the historian completion in Rust transform mode
     * (`historian.runner`). Absent means the harness default, which for OpenCode 1
     * and OpenCode 2 is the host: the module queues the completion and this
     * process's pull loop runs it. Only "broca" leaves the pull loop unbuilt.
     */
    historianRunner?: "broca" | "host";
    /**
     * Operator kill switch for this process's historian pull loop
     * (`historian.host_runner.enabled`). Absent means enabled; it only matters
     * when `historianRunner` is not "broca".
     */
    historianHostRunnerEnabled?: boolean;
    /**
     * Compaction-off mode (issue #266), boot-resolved and process-stable.
     * When true the transform runs additive-only: m[0]/m[1] memory/docs
     * injection, measurement and identity recording stay; every mutating
     * compaction gate (historian, drops, strips, nudges, emergency, markers,
     * tag writes) is off. Precedence: every mutating gate becomes
     * `existingGate && !compactionOff` — the mode wins over both the primary
     * and the subagent path. It does NOT alias fullFeatureMode=false: the
     * m[0]/m[1] injection gate is re-expressed as identity-present AND
     * (fullFeatureMode || compactionOff) so the mode cannot swallow memory
     * delivery.
     */
    compactionOff?: boolean;
    hostCleanupCompactionMarkers?: Parameters<typeof reconcileCompactionMode>[0]["cleanupMarkers"];
    getNotificationParams?: (
        sessionId: string,
    ) => import("./send-session-notification").NotificationParams;
    getModelKey?: (sessionId: string) => string | undefined;
    /**
     * Observed provider-tool-set fingerprint for the session route. This is
     * telemetry only: a change is recorded but never asks m[0] to fold.
     */
    getToolSetHash?: (sessionId: string) => string;
    getToolDefinitionsHash?: (sessionId: string) => string | undefined;
    /**
     * The fingerprint of the tools this session's request sends (names,
     * descriptions and schemas), when the host can see them per request. On a
     * prefix-bound model a change releases signed thinking (see
     * request-tools-release.ts). Only OpenCode 2 supplies it: OpenCode 1's tool
     * hook is shared by every session on a route.
     */
    getRequestToolsFingerprint?: (sessionId: string) => RequestToolsFingerprint | undefined;
    getFallbackModelId?: (sessionId: string) => string | undefined;
    projectPath?: string;
    experimentalUserMemories?: boolean;
    /** False when the dreamer is not runnable, so the historian skips user observations. */
    userObservationsRequested?: boolean;

    /** When true, inject wall-clock gap markers (<!-- +Xm -->) on user messages and
     *  add compact date ranges to compartment headings in <session-history>.
     *  Controlled by `experimental.temporal_awareness` config. */
    experimentalTemporalAwareness?: boolean;
    /** mural.enabled — when true (and the fold's model accepts
     *  images), materializeM0 renders the deterministic mural on demand and folds
     *  its image into the m[0] baseline. */
    muralEnabled?: boolean;
    /** When true, run a second editor pass after historian to clean U: lines.
     *  Enables the historian-editor agent. Controlled by `historian.two_pass` config. */
    historianTwoPass?: boolean;
    historianExpandTools?: Record<string, string | false>;
    liveModelBySession?: LiveModelBySession;
    /**
     * Process-scoped cache of resolved session.directory values. When provided,
     * we look up here before hitting OpenCode's API and populate after a
     * successful lookup. The session→project binding is immutable in OpenCode,
     * so this cache lives until the session is deleted.
     */
    sessionDirectoryBySession?: Map<string, string>;
    /**
     * Process-scoped set of Magic Context's OWN hidden child sessions
     * (historian/dreamer), detected by title prefix
     * at `session.created`. When a session is in this set the transform returns
     * immediately (messages unmodified) — these children have their own fixed
     * agent identity and never use any MC feature, so even reduced-mode work
     * (tagging, heuristic drops) is pure overhead. See live-session-state.ts.
     */
    internalChildSessions?: Set<string>;
    /** Experimental auto-search hint — transform-time ctx_search on each new
     *  user message; when top hit clears the threshold, append a compact
     *  fragment hint to the user message. Controlled by
     *  `experimental.auto_search.*` config. */
    autoSearch?: {
        enabled: boolean;
        scoreThreshold: number;
        minPromptChars: number;
        directory?: string;
        ensureProjectRegistered?: (directory: string, db: ContextDatabase) => Promise<void>;
        /** Caveman word rules for hint fragments, from the user-level `language` setting. */
        wordRules?: CavemanWordRules;
    };
    /**
     * Experimental age-tier caveman text compression — rewrites long
     * user/assistant text parts with progressively aggressive caveman
     * rules based on their position in the eligible tag window. Only runs for
     * primary sessions; subagents are excluded because their context is curated
     * by the parent and they have no ctx_expand recovery path.
     */
    cavemanTextCompression?: {
        enabled: boolean;
        minChars: number;
        /** From the user-level `language` setting; English word rules when absent. */
        wordRules?: CavemanWordRules;
    };
    /** Fire-and-forget active-session embed backfill after transform returns. */
    maybeAutoEmbedSession?: (sessionId: string) => void;
    /**
     * Called once per pass, before either renderer runs, with the session and the
     * host's input messages: the request these messages belong to is being built.
     */
    onMessagesPassStarted?: (sessionId: string, messages: readonly MessageLike[]) => void;
    /**
     * Final host request estimate, including text added after this transform. Never provider usage.
     * `hostAddedTokens` is the part of it the host adds around the transform's
     * output (OpenCode 2's checkpoint message in place of the history head),
     * which a recovery pass adds to its own count before sending.
     */
    hostInputEstimate?: (
        sessionId: string,
    ) => { tokens: number; pressureTokens: number; hostAddedTokens?: number } | undefined;
    /**
     * Read-only report of the single per-pass mutation permission, after the
     * transform finishes. Host mutation code must use this report rather than
     * derive its own permission.
     */
    onPassPermission?: (
        sessionId: string,
        prefixMutationPermitted: boolean,
        commitHostShapeRepair?: (visibleIDs: ReadonlySet<string>) => void,
    ) => void;
    /** The covered row immediately before the host's restored raw window, for diagnostics only. */
    restoredAfterSummaryBoundary?: (sessionId: string) => string | undefined;
    /** Observe durable history publication without changing this pass's rewrite decision. */
    onHistoryPublished?: (sessionId: string) => void;
    /** Stage host-owned row edits on shared permission; commit after dependent thinking omissions. */
    reclaimHostRows?: (
        sessionId: string,
        messages: MessageLike[],
        permitted: boolean,
        /** Covered host instruction rows this pass serves ahead of `messages`. */
        covered: MessageLike[],
    ) => HostRowReclaim;
    /** Resolved project mode. Rust mode bypasses every TS mutation below. */
    transformMode?: "ts" | "rust";
    /** Prompt-surface routing and USER description overrides forwarded to Rust mode. */
    promptSurface?: PromptSurfaceConfig;
    /** Resolves trusted USER guidance files before crossing the module boundary. */
    promptSurfaceRuntime?: PromptSurfaceRuntime;
    /** Module transport injected by the hook; tests use a deterministic mock. */
    rustModeModuleClient?: RustModeModuleClient;
    rustModeProjectRoot?: string;
    onRustModeParked?: (sessionId: string, message: string) => void;
    onRustEngineReconnectRefusal?: (args: {
        sessionId: string;
        projectRoot: string;
        refusedUserMessageId: string;
        providerProvenEmergency: boolean;
        compactionOff: boolean;
    }) => void;
    rustMemorySyncRequestedSessions?: Set<string>;
    /**
     * Which projection of the OpenCode store this host serves. Supplied by the
     * OpenCode 1 and OpenCode 2 hooks; omitted by every other harness, which
     * keeps them (Pi in particular) out of the coordinate rebase entirely.
     */
    storeGeneration?: CoordinateGeneration;
    /**
     * Passed to tagging for assistant text restored from a saved source copy (see
     * `TagMessagesOptions.normalizeRestoredAssistantText`). Only the OpenCode 2
     * adapter supplies it.
     */
    normalizeRestoredAssistantText?: (text: string, providerID?: string) => string;
    refreshSourceContents?: (sessionId: string) => boolean;
}

export function resolveTransformHostSeams(
    deps: Pick<
        TransformDeps,
        | "hostRawMessages"
        | "hostMessageReconciliationSource"
        | "hostPrepareRawOrdinals"
        | "hostProtectedTailBoundary"
        | "hostModelFallback"
        | "hostRefusalNotice"
        | "hostRefuse"
    >,
) {
    return {
        hostRawMessages: deps.hostRawMessages ?? readRawSessionMessages,
        hostMessageReconciliationSource:
            deps.hostMessageReconciliationSource ?? readRawSessionMessages,
        hostPrepareRawOrdinals: deps.hostPrepareRawOrdinals ?? prepareRawSessionOrdinals,
        hostProtectedTailBoundary:
            deps.hostProtectedTailBoundary ?? resolveOpenCodeProtectedTailBoundary,
        hostModelFallback: deps.hostModelFallback ?? findLastAssistantModelFromOpenCodeDb,
        hostRefusalNotice: deps.hostRefusalNotice ?? sendEmergencyRefusalNotice,
        hostRefuse: deps.hostRefuse ?? abortSessionFailClosed,
    };
}

function fitRequestCounts(
    served: FinalWireTokenEstimate,
    systemPromptTokens: number,
    exactToolDefinitionTokens: number | undefined,
) {
    const routeToolDefinitionTokens =
        (served.rawComponents?.tools ?? served.messageTokens.toolCall) -
        served.messageTokens.toolCall;
    const rawTokens = served.rawTokens ?? served.tokens;
    // Count the current OpenCode 2 tool definitions instead of a scaled copy of
    // the session's last tool count or a persisted route measurement. Keep the
    // system prompt and messages in the count even if the host cut older history.
    const localTokens =
        exactToolDefinitionTokens !== undefined
            ? rawTokens - routeToolDefinitionTokens + exactToolDefinitionTokens
            : served.toolDefinitionsMeasured
              ? rawTokens
              : Math.max(0, systemPromptTokens) +
                served.messageTokens.conversation +
                served.messageTokens.toolCall;
    const toolDefinitionTokens =
        exactToolDefinitionTokens ??
        (served.toolDefinitionsMeasured ? routeToolDefinitionTokens : 0);
    // A calibrated total includes the route's tool count. A provider prefix
    // was measured by the provider and does not use that count.
    const provenTokens =
        served.refusalGrade &&
        (exactToolDefinitionTokens === undefined || served.refusalBasis === "provider-prefix")
            ? served.refusalTokens
            : undefined;
    return { localTokens, toolDefinitionTokens, provenTokens };
}

// A control entry for the thinking-omission ledger, not a message id. After a
// signed-fit refusal, check later requests against the model window even if thinking was omitted.
const SIGNED_FIT_REFUSED_MARKER = "signed_fit:refused:v1";

export function rendersCompartmentHistory(isSubagent: boolean, compactionOff: boolean): boolean {
    return !isSubagent && !compactionOff;
}

/**
 * How a pass runs again after its emergency drop alone did not make a refused
 * request fit: this time it waits for the historian run it already started.
 */
export interface JoinRetry {
    run: ActiveCompartmentRun;
    /** Size of the request the first attempt ended with, after its drops. */
    unsentInputTokens: number;
    /** The newest tag `unsentInputTokens` counted, when it did not count them all. */
    newestCountedTag?: number;
}

export function createTransform(deps: TransformDeps) {
    registerSystemDateRefresh(deps.historyRefreshSessions);
    const finalWireUsage = createFinalWireUsageTracker();
    const host = resolveTransformHostSeams(deps);
    const loadedSessions = new Set<string>();
    type LastGoodFence = NonNullable<Parameters<typeof saveLkgSlotToDb>[4]>;
    type LastGoodPublication = { fence: LastGoodFence; handledByDispose: boolean };
    const lastGoodPublications = deps.trackLastGoodForDispose
        ? new WeakMap<object, LastGoodPublication>()
        : undefined;
    // Share the queued callback's copy so disposal can save it even after eviction.
    // The callback removes this reference on completion, whether it saved or failed.
    const queuedLastGood = deps.trackLastGoodForDispose
        ? new Map<
              string,
              { slot: LkgSlot; publication: LastGoodPublication; isCurrent: () => boolean }
          >()
        : undefined;
    let disposingLastGood = false;
    const prefixHoldLogTurnIds = new Map<string, string | null>();
    const thinkingFitRetries = new Set<string>();
    // Sessions whose compaction mode changed in this process and that have not
    // finished a pass in the new mode yet. The flag outlives a pass that fails
    // before its thinking strip is recorded, so the retry still strips.
    const compactionModeTransitionPending = new Set<string>();
    // Called when a session is deleted, on both hosts.
    const clearSessionLogState = (sessionId: string): void => {
        prefixHoldLogTurnIds.delete(sessionId);
        clearDiagnosticLogState(sessionId);
        forgetHistoryBoundaryRecovery(sessionId);
    };
    // Sessions whose history was clearly over the model's window, with no
    // Magic Context state to send in its place, on a pass that could not bring
    // it under. Each later pass is checked again until one is served under the
    // window, because the usage reading such a pass sees is not this request's:
    // it is missing, or on an OpenCode 2 fork it is the parent's last reply.
    const unmanagedOverWindowSessions = new Set<string>();
    // The local count of the last served request, for the execute decision of
    // a session whose provider reports no usage (see local-wire-reading.ts).
    const localWireReadings = createLocalWireReadings();
    const rustModeTransform =
        deps.transformMode === "rust" && deps.rustModeModuleClient
            ? createRustModeTransform(deps, {
                  moduleClient: deps.rustModeModuleClient,
                  hostClient: deps.client,
                  projectRoot: deps.rustModeProjectRoot,
                  notifyParked: deps.onRustModeParked,
                  onEngineReconnectRefusal: deps.onRustEngineReconnectRefusal,
                  memorySyncRequestedSessions: deps.rustMemorySyncRequestedSessions,
              })
            : undefined;
    let entryReuse: { reused: number; retained: number; retainedBytes: number } | undefined;
    const pendingDropEligibility = createPendingDropEligibilityCache();
    const projectEntry = createLkgEntryProjector({
        onReuse: (stats) => {
            entryReuse = stats;
        },
    });
    const deferredHistoryRefreshSessions = (deps.deferredHistoryRefreshSessions ??=
        new Set<string>());
    const deferredMaterializationSessions = (deps.deferredMaterializationSessions ??=
        new Set<string>());

    const observeCommitNudgeTransition = (
        sessionId: string,
        hasRecentCommit: boolean,
        isSubagent: boolean,
    ): void => {
        const hadPriorCommitState = deps.commitSeenLastPass?.has(sessionId) ?? false;
        const sawCommitLastPass = deps.commitSeenLastPass?.get(sessionId) ?? false;
        // The first pass establishes a restart-safe baseline. Only a later
        // absent→present edge is a new commit, and subagents never deliver note nudges.
        if (!isSubagent && hadPriorCommitState && hasRecentCommit && !sawCommitLastPass) {
            onNoteTrigger(deps.db, sessionId, "commit_detected");
        }
        deps.commitSeenLastPass?.set(sessionId, hasRecentCommit);
    };

    const transform = async (
        _input: Record<string, never>,
        output: {
            messages: unknown[];
            /** A host may provide a sizing-only view of its post-hook request for admission. */
            inputForFinalFit?: (
                checkpointRebuildPermitted: boolean,
            ) => FinalWireTokenEstimateInput | undefined;
            projectEmergencyWire?: (
                messagesForSizing: () => readonly MessageLike[],
                canEditWholePrefix: boolean,
                imageBudgetRecovery: boolean,
            ) => EmergencyWireProjection | undefined;
        },
        warmFitRetry?: { tokens: number; limit: number },
        joinRetry?: JoinRetry,
    ): Promise<void> => {
        const startTime = performance.now();
        const historianRun = deps.resolveHistorianRun?.();
        const messages = output.messages as MessageLike[];
        // Captured before Magic Context edits anything, so only parts the host
        // delivered can count as another plugin's. In Rust mode the module does
        // the tagging, so this collector isn't used there.
        const foreignTextParts =
            deps.transformMode === "rust" ? undefined : deps.collectForeignTextParts?.(messages);
        // The entry order, for the signed-thinking fit snapshot taken once the
        // hold is decided (see takeSignedThinkingFitSnapshot). No message or
        // part is edited before that point; only covered instruction rows are
        // taken out of the array just below.
        const entryOrderForThinkingFit = messages.slice();
        // Covered instruction rows restored by the OpenCode 2 hook stay out of
        // every stage until postprocess decides whether this session serves them.
        const coveredHostInstructions = takeCoveredInstructionRows(messages);
        const passOutcome = createPassOutcome();
        const tSessionId = performance.now();
        const sessionId = findSessionId(messages);
        if (!sessionId) {
            return;
        }
        deps.onMessagesPassStarted?.(sessionId, messages);
        const dateRequest =
            systemDateRequestForOutput(deps.historyRefreshSessions, output) ??
            beginSystemDateRequest(
                deps.historyRefreshSessions,
                sessionId,
                "messages",
                systemDateTurnId(messages),
                systemDateRequestIdentity(output),
            );
        bindSystemDateRequest(output, dateRequest);
        const temporalCandidates = deps.experimentalTemporalAwareness
            ? collectTemporalCandidates(messages)
            : undefined;
        const temporalReplayIds = temporalCandidates
            ? messages.flatMap((message) => (message.info.id ? [message.info.id] : []))
            : undefined;
        logTransformTiming(sessionId, "findSessionId", tSessionId, `messages=${messages.length}`);
        const tLkgEntry = performance.now();
        // The Rust adapter captures its own last-known-good input snapshot and returns
        // before the TypeScript capture, so it does not need this entry projection.
        // Covered instructions still belong to the proof, even while working
        // stages set them aside: replay can serve their saved bytes too.
        const lkgInput =
            deps.transformMode === "rust" ? [] : projectEntry(sessionId, entryOrderForThinkingFit);
        const recovery =
            deps.compactionOff || deps.transformMode === "rust"
                ? {}
                : readLkgRecoveryPrefix(sessionId, lkgInput, messages, deps.db);
        const recoveryTailSources: { identity: string; pristineSystem?: MessageLike }[] = [];
        if (recovery.prefix) {
            const priorIdentities = new Set(recovery.prefix.inputs.map((input) => input.id));
            lkgInput.forEach((input, index) => {
                const identity = lkgInputIdentity(input.id, input.role, index);
                if (!identity || priorIdentities.has(identity)) return;
                recoveryTailSources.push({
                    identity,
                    // Anonymous instructions have no taggable host id. Freeze
                    // their pristine bytes before stages edit the working tail.
                    pristineSystem:
                        input.id === null && input.role === "system"
                            ? structuredClone(entryOrderForThinkingFit[index])
                            : undefined,
                });
            });
        }
        // Messages an earlier last-good replay served untagged that still go out
        // untagged: the in-memory recovery prefix's set and, after a restart, the
        // durable record of it. Ordinary tagging skips them until a pass allowed
        // to rewrite the prefix tags them (normalizeRecoveryTail below), so a pass
        // that must not change served bytes keeps them byte-identical.
        const persistedUntaggedInputIds =
            deps.compactionOff || deps.transformMode === "rust"
                ? []
                : readPersistedLkgUntaggedInputIds(deps.db, sessionId);
        const untaggedReplayIds = new Set<string>([
            ...(recovery.prefix?.untaggedInputIds ?? []),
            ...persistedUntaggedInputIds,
        ]);
        logTransformTiming(
            sessionId,
            "lkg.entryProjection",
            tLkgEntry,
            deps.transformMode === "rust" || !entryReuse
                ? undefined
                : `reused=${entryReuse.reused} retained=${entryReuse.retained} retainedBytes=${entryReuse.retainedBytes}`,
        );
        const resolvedSessionId = sessionId;
        const runNotificationParams = (sid: string) => {
            const params = deps.getNotificationParams?.(sid) ?? {};
            return historianRun?.toastDurationMs === undefined
                ? params
                : { ...params, toastDurationMs: historianRun.toastDurationMs };
        };
        beginLkgPass(sessionId);
        clearOpenCodePendingTransformDecision(sessionId, messages);

        const db = deps.db;

        // Every newly touched session prepares its rank checkpoints off-thread.
        // Preparation has a bounded asynchronous deadline. An unavailable rank
        // never triggers a full count here: a required read degrades the pass to
        // the last-good replay path instead of serving an approximate ordinal.
        try {
            const tPrepare = performance.now();
            const ready = await host.hostPrepareRawOrdinals(sessionId);
            logTransformTiming(sessionId, "rawOrdinals.prepare", tPrepare, `ready=${ready}`);
        } catch (error) {
            sessionLog(sessionId, "transform: canonical ordinal warm-up threw:", error);
        }

        // A stage this pass cannot be served without has failed: the session's
        // saved drops, truncations, history cut or emergency state would be
        // missing from the output, so the request could be far larger than the
        // last one (or differ from it on a pass that must replay it unchanged).
        // Record the degradation and stop the pass; the messages wrapper then
        // replays the last good request or refuses the turn. Compaction-off
        // mode keeps going instead: native compaction owns the window there,
        // the pass only adds blocks, and on any thrown error the wrapper would
        // serve the input unchanged anyway.
        const failPass = (
            site: PassDegradationSite,
            error: unknown,
            kind?: PassDegradationKind,
        ): void => {
            passOutcome.record(site, kind);
            if (deps.compactionOff === true) return;
            throw degradedPassError(site, error);
        };

        const structuralSentinelUpgradeFailed =
            deps.storeGeneration === "v1" &&
            !deps.compactionOff &&
            deps.transformMode !== "rust" &&
            prepareStructuralSentinelChoices({ db, sessionId, messages })
                .structuralSentinelUpgrade === undefined;

        // Runs before anything reads a saved coordinate. Every ordinal this
        // session stored is a position in the message list some host served; if
        // the host in front of us serves a different projection of the same
        // conversation, those positions must be re-derived from the surviving
        // message ids first. A failure stops this pass rather than trimming
        // against stale positions; the generation stamp is only written on
        // success, so the next pass retries.
        if (deps.storeGeneration !== undefined) {
            try {
                // The module keeps its own copy of this conversation, keyed on the
                // numbering the previous host served. Nothing re-derives that copy,
                // so it is deleted before the host rows are renumbered and re-seeded
                // cold from the rebased rows on this same pass. Doing it first is
                // what makes a failure recoverable: the generation stamp is written
                // by the rebase below, so throwing here leaves the session on its old
                // generation and the next pass tries the whole sequence again.
                if (
                    rustModeTransform &&
                    readCoordinateGeneration(db, sessionId) !== deps.storeGeneration
                ) {
                    clearRustModeBoundaryRecord(db, sessionId);
                    await rustModeTransform.clearSession(sessionId);
                    sessionLog(
                        sessionId,
                        `rust module session deleted before the store projection rebase to ${deps.storeGeneration}; the next serve seeds cold`,
                    );
                }
                await rebaseSessionCoordinatesAsync({
                    db,
                    sessionId,
                    generation: deps.storeGeneration,
                    readMessages: host.hostRawMessages,
                });
            } catch (error) {
                sessionLog(
                    sessionId,
                    "store projection rebase failed (retrying next pass):",
                    error,
                );
                failPass("store-generation-rebase-failure", error);
            }
        }

        if (deps.client !== undefined || deps.hostMessageReconciliationSource !== undefined) {
            withoutSqliteTransformPass(() =>
                scheduleReconciliation(db, sessionId, host.hostMessageReconciliationSource),
            );
        }

        const tUserMsg = performance.now();
        const currentTurnId = findLastUserMessageId(messages);
        const activeAgent = activeAgentFromMessages(messages);
        logTransformTiming(sessionId, "findLastUserMessageId", tUserMsg);

        const tMeta = performance.now();
        let sessionMeta: import("../../features/magic-context/types").SessionMeta | undefined;
        try {
            sessionMeta = getOrCreateSessionMeta(db, sessionId);
            const ttlModel =
                findNewestUserModel(messages) ??
                deps.liveModelBySession?.get(sessionId) ??
                findLastAssistantModel(messages);
            const ttlConfig = deps.sampleCacheTtlConfig?.();
            sessionMeta.cacheTtl = resolveSessionCacheTtl(
                db,
                sessionId,
                ttlConfig?.cache_ttl ?? deps.cacheTtlConfig,
                ttlModel ? `${ttlModel.providerID}/${ttlModel.modelID}` : undefined,
                ttlConfig?.cacheTtlConfigured ?? deps.cacheTtlConfigured,
            ).value;
        } catch (error) {
            sessionLog(sessionId, "transform failed reading session meta:", error);
            // Returning here would hand the host its raw messages, without any
            // of the session's saved reductions.
            failPass("session-meta-early-return", error, "fatal");
            return;
        }
        logTransformTiming(sessionId, "getOrCreateSessionMeta", tMeta);

        // Read before anything in this pass trims the messages: a native host
        // compaction is recognised by the rows at the head of the host window.
        let hostCompaction: HostCompactionWindow | null = null;
        try {
            hostCompaction = findHostCompactionWindow(
                messages,
                () => getPersistedCompactionMarkerState(db, sessionId)?.summaryMessageId || null,
            );
            if (
                hostCompaction &&
                hostCompactionLoggedBySession.get(sessionId) !== hostCompaction.summaryMessageId
            ) {
                hostCompactionLoggedBySession.set(sessionId, hostCompaction.summaryMessageId);
                sessionLog(
                    sessionId,
                    `transform: native host compaction heads the window (request ${hostCompaction.compactionMessageId}, summary ${hostCompaction.summaryMessageId}, completed ${hostCompaction.completedAt}); a baseline older than it folds on this pass`,
                );
            }
        } catch (error) {
            sessionLog(sessionId, "transform: reading the host compaction head failed:", error);
        }

        // Magic Context's OWN hidden children (historian/dreamer)
        // are fully exempt from the transform. They have a
        // fixed agent identity + single-shot/bounded job and use zero MC
        // features, so even reduced-mode work (tagging, heuristic drops) is
        // pure overhead and conceptual noise. Detected at session.created by
        // the `magic-context-` title prefix. Returning here leaves messages
        // unmodified. (Worst case the very first pass races the session.created
        // event and runs reduced-mode once — harmless for these short sessions.)
        if (deps.internalChildSessions?.has(sessionId)) {
            sessionLog(sessionId, "transform skipped (internal magic-context child session)");
            return;
        }

        // Compaction mode is session hygiene shared by both renderer authorities.
        // Resolve it before either mode can return so stale markers and latches are
        // reconciled even when Rust owns normal transform rendering.
        const compactionOff = deps.compactionOff === true;

        // Mode-transition reconciliation runs on every pass and is a no-op
        // once the session's durable record matches the boot-resolved mode —
        // so the transition work (marker cleanup, latch/intent/pending-op
        // clears, catch-up signal) happens exactly once per session, on the
        // first pass after a restart that changed the resolved value. A notice
        // transition first stages a durable pending record, then commits its
        // settled value only after delivery; a failure therefore retries the
        // same logical transition across process restarts.
        try {
            const transition = reconcileCompactionMode({
                db,
                sessionId,
                compactionOff,
                historianRunnable: deps.historianRunnable !== false,
                compartmentInProgress: sessionMeta.compartmentInProgress,
                cleanupMarkers: deps.hostCleanupCompactionMarkers,
            });
            const hasTransitionEffects =
                transition.recordToWrite !== null ||
                transition.notice !== null ||
                transition.invalidatedM0Baseline ||
                transition.clearedCompartmentInProgress ||
                transition.historianCatchUpSignaled;
            if (hasTransitionEffects) {
                if (transition.invalidatedM0Baseline) {
                    // A mode switch: the next postprocess strips signed thinking
                    // bound to the previous mode's message bytes.
                    compactionModeTransitionPending.add(sessionId);
                    // The persisted baseline bytes were nulled; drop the
                    // pass-local copies too so this pass re-materializes
                    // instead of replaying the pre-flip render.
                    sessionMeta = {
                        ...sessionMeta,
                        cachedM0Bytes: null,
                        cachedM1Bytes: null,
                        cachedM0MuralDataUrl: null,
                        cachedM0MuralHash: null,
                    };
                }
                if (transition.clearedCompartmentInProgress) {
                    sessionMeta = { ...sessionMeta, compartmentInProgress: false };
                }
                if (transition.historianCatchUpSignaled) {
                    sessionMeta = { ...sessionMeta, compartmentInProgress: true };
                }
                const notice = transition.notice;
                // A missing client is the existing no-notification test/headless
                // seam. Production OpenCode transforms always provide one; when
                // present, its delivery result controls whether the settled record
                // commits. The reconciler has already persisted a pending notice
                // record, so a restart retries instead of losing this delivery.
                let noticeDelivered = notice === null || deps.client === undefined;
                if (notice && deps.client) {
                    // Out-of-band only — never the message array or nudge
                    // channels. A failed delivery leaves the durable pending
                    // record in place, accepting a duplicate after a crash
                    // rather than permanently losing the notice.
                    noticeDelivered =
                        (await sendStatusNotification(
                            deps.client,
                            sessionId,
                            notice,
                            runNotificationParams(sessionId) ?? {},
                        )) === "sent";
                }
                if (noticeDelivered && transition.recordToWrite !== null) {
                    commitCompactionModeRecord(db, sessionId, transition.recordToWrite);
                } else if (!noticeDelivered) {
                    sessionLog(
                        sessionId,
                        "compaction mode notice was not delivered; durable pending record will retry on the next pass",
                    );
                }
            }
        } catch (error) {
            sessionLog(sessionId, "compaction mode transition failed (retrying next pass):", error);
            // A half-applied transition leaves this pass on a stale m[0]/m[1]
            // baseline or marker state that a completed one would have replaced.
            failPass("compaction-mode-transition-failure", error);
        }

        // Read the agent and session permissions for ctx_reduce before either
        // renderer freezes the ctx_reduce verdict below. OpenCode keeps those
        // permissions off the first user message's tools map, so without this
        // read a session whose agent denies ctx_reduce would still get §N§ tags,
        // reduce guidance, and nudges. This is a no-op once the verdict froze,
        // so a later permission change never flips provider-visible bytes.
        if (deps.client !== undefined && !compactionOff) {
            await primeCtxReduceSpawnPermission(
                deps.client,
                sessionId,
                spawnAgentFromMessages(messages),
            );
        }

        // Rust mode is an authority adapter, not a second implementation of the
        // TypeScript renderer. Compaction-off still dispatches so the module can
        // provide the shared additive-only memory/docs contract.
        if (deps.transformMode === "rust") {
            if (!rustModeTransform) {
                // Production wiring always builds a module client in Rust mode,
                // so this is a wiring fault. Returning would serve the raw input.
                sessionLog(sessionId, "rust transform unavailable; not serving raw messages");
                failPass(
                    "rust-transform-unavailable",
                    new Error("Rust mode is configured without a module client"),
                );
                return;
            }
            if (!compactionOff) {
                observeCommitNudgeTransition(
                    sessionId,
                    hasRecentAssistantCommit(messages),
                    sessionMeta.isSubagent,
                );
            }
            await rustModeTransform.run(sessionId, messages, output, sessionMeta);
            // Rust returns before the TypeScript post-pass hook below. Run the
            // host-owned embedding trigger after either implementation publishes.
            withoutSqliteTransformPass(() => deps.maybeAutoEmbedSession?.(sessionId));
            return;
        }

        // System prompt change detection is handled in experimental.chat.system.transform
        // (see system-prompt-hash.ts), not here. The messages transform only receives
        // user/assistant messages, not the system prompt.

        // Freeze the harness-derived suffix shape before tagging, structural-noise
        // sentinels, and synthetic injections can alter the live message graph.
        const trailingBlankSourceDecisions = snapshotTrailingBlankSourceDecisions(messages);

        const reducedMode = sessionMeta.isSubagent;
        const fullFeatureMode = !reducedMode;
        // Compaction-off mode (issue #266) is a THIRD flag, orthogonal to the
        // subagent split above: every mutating gate below becomes
        // `existingGate && !compactionOff`, and the m[0]/m[1] injection gate
        // is re-expressed as identity-present AND (fullFeatureMode ||
        // compactionOff) so the mode cannot swallow memory delivery.

        // §N§ prefix + ctx_reduce + Channel 1 are gated on this single signal,
        // NOT on subagent status. `ctx_reduce` is registered process-globally
        // (tool-registry.ts), so subagents may have the tool — they just need
        // the §N§ prefix + Channel 1 baseline + guidance to use it.
        //
        // ALSO gated on the session's actual tool availability: a parent agent
        // can spawn this session with an explicit allow-list tools map that
        // filters ctx_reduce out entirely — §N§ prefixes and nudges for a tool
        // the model can't call are pure overhead plus cargo-cult risk. The
        // verdict is frozen per session (first user message's tools map) so it
        // can never flap mid-session and bust the cache.
        const ctxReduceAvailability: CtxReduceAvailabilityVerdict =
            resolveCtxReduceAvailabilityFromMessages(sessionId, messages);
        const ctxReduceCallable = ctxReduceAvailability.callable;

        // Same frozen-per-session verdict for the native `todowrite` tool. When
        // a session's tools map filters todowrite out, the synthetic todo-pair
        // injection (postprocess B7 block) must not replay a pair for a tool the
        // model cannot call. Resolved here from the same first-user-message map
        // so the verdict is frozen identically and never flaps mid-session.
        const todowriteAvailability: ToolAvailabilityVerdict =
            resolveTodowriteAvailabilityFromMessages(sessionId, messages);

        // Resolve the *session's* working directory, not the OpenCode launch
        // directory. When the user runs `opencode -s <id>` from outside the
        // project, `deps.directory` (captured at plugin init) reflects the
        // launch dir (often $HOME) while the session itself is bound to the
        // project. Historian/dreamer/recomp child sessions and project-scoped
        // memory all need the session's real directory.
        //
        // We call `client.session.get(...)` (OpenCode's public SDK) once per
        // session per plugin-process lifetime and cache the result in
        // `liveSessionState.sessionDirectoryBySession`. The session→project
        // binding is immutable in OpenCode (the `directory` field is set at
        // session create time and never modified), so caching for the entire
        // session lifetime is safe.
        //
        // Without the cache, this HTTP round trip ran on every transform pass
        // and was observed to take 1.5s+ for large sessions under Electron
        // Desktop, dominating transform latency. We deliberately keep using
        // the public SDK rather than reading OpenCode's internal SQLite
        // directly — the schema is OpenCode's private contract and could
        // change without notice.
        //
        // session.get failure is non-fatal — fall back to deps.directory so
        // transform never blocks on a permanent SDK error.
        let sessionDirectory: string = deps.directory ?? "";
        let sessionDirectoryResolvedFromHost = false;
        let sessionDirectoryFellBack = false;
        const cachedDirectory = deps.sessionDirectoryBySession?.get(sessionId);
        if (cachedDirectory && cachedDirectory.length > 0) {
            sessionDirectory = cachedDirectory;
            sessionDirectoryResolvedFromHost = true;
        } else if (deps.client !== undefined) {
            try {
                const sessionResponse = await deps.client.session
                    .get({ path: { id: sessionId } })
                    .catch(() => null);
                const sessionInfo = (sessionResponse as { data?: { directory?: string } } | null)
                    ?.data;
                if (
                    sessionInfo &&
                    typeof sessionInfo.directory === "string" &&
                    sessionInfo.directory.length > 0
                ) {
                    sessionDirectory = sessionInfo.directory;
                    // Populate cache for future transforms in this session.
                    // Don't cache the fallback (deps.directory) — it might be
                    // wrong for `opencode -s <id>` launches from a different
                    // cwd, and the next transform should retry the SDK lookup.
                    deps.sessionDirectoryBySession?.set(sessionId, sessionDirectory);
                    sessionDirectoryResolvedFromHost = true;
                }
            } catch (error) {
                passOutcome.record("session-directory-fallback");
                sessionLog(sessionId, "session directory lookup failed; using fallback:", error);
            }
            if (!sessionDirectoryResolvedFromHost) {
                passOutcome.record("session-directory-fallback");
                sessionDirectoryFellBack = true;
            }
        }
        // The launch directory can belong to a different project than the
        // session (`opencode -s <id>` started elsewhere). A pass that fell back
        // to it must not render that project's memories and docs into m[0]/m[1]:
        // a rebuild is persisted and replayed by every later pass. When a frozen
        // pair exists, this pass replays it byte-identically, as a defer pass
        // does, and leaves every rebuild signal pending for the next pass that
        // resolves the directory. Two cases render with the launch directory,
        // as they always have: a session with nothing frozen yet, and one the
        // host has never resolved (no stored project binding), whose frozen
        // pair was itself rendered with the launch directory.
        const activeThinkingModel =
            findLastAssistantModel(messages) ?? deps.liveModelBySession?.get(sessionId);
        const thinkingRecoveryModel =
            findNewestUserModel(messages) ?? deps.liveModelBySession?.get(sessionId);
        // A binding recovery this process applied but could not clear is
        // cleared here, before anything reads the column it shares with the
        // latest-turn recovery. While the clear keeps failing, the recovery is
        // not applied again: its strips are saved and replay on every pass, and
        // applying it again would strip thinking produced after it.
        try {
            retryBindingRecoveryClear(db, sessionId);
        } catch (error) {
            sessionLog(sessionId, "thinking binding recovery: retried clear failed:", error);
        }
        const appliedBindingRecoveryTarget = bindingRecoveryAwaitingClear(sessionId);
        const thinkingRecovery = prepareLatestThinkingRecovery({
            db,
            sessionId,
            messages,
            id: (message) => (message as MessageLike)?.info.id,
            parts: (message) => (message as MessageLike)?.parts ?? [],
            // The model the request goes to, as resolved further below.
            modelID: thinkingRecoveryModel?.modelID,
            providerID: thinkingRecoveryModel?.providerID,
        });
        if (thinkingRecovery.ended) deps.pendingMaterializationSessions?.add(sessionId);
        let restoreLatestTurnOriginals: (() => void) | undefined;
        let activeThinkingTurn = hasActiveAnthropicThinkingTurn(
            messages,
            activeThinkingModel?.providerID,
            activeThinkingModel?.modelID,
        );
        const unresolvedDirectoryHold =
            sessionDirectoryFellBack &&
            sessionMeta.cachedM0Bytes != null &&
            sessionMeta.cachedM1Bytes != null &&
            (() => {
                try {
                    return hasRecordedSessionProjectIdentity(db, sessionId);
                } catch {
                    // Unknown: keep the frozen pair rather than risk a rebuild.
                    return true;
                }
            })();
        // Whether this pass is held for recent heavy signed thinking is decided
        // once the execute threshold and the pass's usage are known (see
        // decideSignedThinkingHold below). Until then only the directory freeze
        // applies.
        let activeThinkingPrefixHold = false;
        let freezeM0M1 = unresolvedDirectoryHold;
        const compartmentDirectory = sessionDirectory;
        const historianRunnable = deps.historianRunnable !== false;
        const canRunCompartments =
            fullFeatureMode &&
            !compactionOff &&
            historianRunnable &&
            (deps.client !== undefined || deps.hiddenCompletionExecutor !== undefined) &&
            compartmentDirectory.length > 0;
        const fallbackModelId = deps.getFallbackModelId?.(sessionId);

        // OpenCode 2 supplies the current request model on the draft, which its
        // context hook records as the live model before this pass. OpenCode 1
        // selects it from the newest user message; the last assistant may still
        // belong to the previous model on a switching turn. A caller that runs
        // the transform without a live model still gets the newest user
        // message's model before the last assistant's, on both hosts.
        const liveModel = deps.liveModelBySession?.get(sessionId);
        const newestUserModel = findNewestUserModel(messages);
        const currentOutgoingModel =
            (deps.storeGeneration === "v2" ? liveModel : newestUserModel) ??
            liveModel ??
            newestUserModel ??
            findLastAssistantModel(messages);
        const recoveredBudgetModel = !currentOutgoingModel
            ? host.hostModelFallback(sessionId)
            : null;
        const modelForCalibration = currentOutgoingModel ?? recoveredBudgetModel;
        const calibrationModelKey = modelForCalibration
            ? resolveModelKey(modelForCalibration.providerID, modelForCalibration.modelID)
            : deps.getModelKey?.(sessionId);
        const passCalibration = sessionDecisionCalibration(db, sessionId, {
            modelKey: calibrationModelKey,
            bustPermitted: false,
            adoptOnModelSwitch: true,
            bustReason: "model-switch",
            onAdopt: (message) => sessionLog(sessionId, message),
        });

        // A foreign commit (including message indexing) invalidates even a warm
        // owner digest. Preparing it without waiting can skip the only pass with
        // enough pressure to start the historian. Wait before taking usage and
        // decision snapshots, not after preparing the render from those snapshots.
        if (fullFeatureMode && !compactionOff && historianRunnable) {
            const tOwners = performance.now();
            await waitForTagOwners(db, sessionId, passCalibration.proseRatio);
            sessionMeta = getOrCreateSessionMeta(db, sessionId);
            logTransformTiming(sessionId, "tagOwners.prepare", tOwners);
        }

        // The model changed since the last measured turn (set below).
        let modelChangedSinceLastUsage = false;
        const tModelDetect = performance.now();
        // Snapshot persisted usage BEFORE any reset this pass. Both the
        // model-change clear (just below) and the first-pass reset (further down)
        // zero last_context_percentage / last_input_tokens; the proactive
        // shrinking-switch arm and the protected-tail boundary sizing need the
        // pre-reset values, so capture them once, here, up front.
        const persistedUsageBeforeResets = contextUsagePassSnapshot(sessionMeta).persistedUsage;

        // Detect model changes early in the transform, BEFORE loading context
        // usage, so threshold checks (95% blocking, 80% emergency nudge) and the
        // history budget don't run on the previous model's numbers.
        if (deps.liveModelBySession) {
            if (currentOutgoingModel) {
                // Always track the outgoing model as the live model (seeds an
                // empty map after restart; keeps it current otherwise).
                deps.liveModelBySession.set(sessionId, currentOutgoingModel);

                // Model-change detection drives stale per-model state clearing.
                // Trigger off the model that produced the LAST PERSISTED USAGE
                // (lastObservedModelKey), NOT the volatile liveModelBySession: on
                // a LIVE switch chat.message has already set liveModelBySession to
                // the new model before transform runs, so a liveModel-vs-outgoing
                // comparison never sees the change, and hook-handlers.ts does not
                // clear on a live switch either. The persisted usage's model is
                // the authoritative "what the last measured turn ran on" signal;
                // when it differs from the outgoing model the model genuinely
                // changed since the last turn, so the old model's detected-limit /
                // reasoning watermark / emergency state must be cleared. One
                // trigger covers live switch, cold start, and fork alike.
                const outgoingModelKey = resolveModelKey(
                    currentOutgoingModel.providerID,
                    currentOutgoingModel.modelID,
                );
                const lastUsageModelKey = persistedUsageBeforeResets?.lastObservedModelKey ?? null;
                const modelChangedSinceUsage =
                    lastUsageModelKey != null &&
                    outgoingModelKey != null &&
                    piModelRefToCanonical(lastUsageModelKey) !==
                        piModelRefToCanonical(outgoingModelKey);
                // A detected limit belongs to the model whose provider reported
                // it. The usage-based trigger above can miss leaving that model:
                // the last usage is only updated by an accepted reply, so a model
                // whose only request was refused never becomes the last usage
                // model, and a reset leaves no usage to compare with at all.
                // Checking the stored limit's own model key against the outgoing
                // model on every pass clears it whenever the session is not on
                // that model, as Pi does on every model switch. A limit with no
                // model key is left alone: nothing says which model it belongs to.
                const storedOverflow = getOverflowState(db, sessionId);
                const detectedLimitForOtherModel =
                    outgoingModelKey != null &&
                    storedOverflow.detectedContextLimit > 0 &&
                    storedOverflow.detectedContextLimitModelKey !== null &&
                    storedOverflow.detectedContextLimitModelKey !==
                        piModelRefToCanonical(outgoingModelKey);
                if (detectedLimitForOtherModel && !modelChangedSinceUsage) {
                    sessionLog(
                        sessionId,
                        `transform: clearing detected limit ${storedOverflow.detectedContextLimit} and overflow recovery recorded for ${storedOverflow.detectedContextLimitModelKey}; outgoing model is ${outgoingModelKey}`,
                    );
                    clearDetectedContextLimit(db, sessionId);
                    clearEmergencyRecovery(db, sessionId);
                    forgetHistoryBoundaryRecovery(sessionId);
                }
                modelChangedSinceLastUsage = modelChangedSinceUsage;
                if (modelChangedSinceUsage) {
                    const preserveOutgoingOverflow =
                        storedOverflow.detectedContextLimit > 0 &&
                        storedOverflow.detectedContextLimitModelKey !== null &&
                        !detectedLimitForOtherModel;
                    dropSlot(sessionId, "model-change");
                    sessionLog(
                        sessionId,
                        `transform: model change since last usage (${lastUsageModelKey} -> ${outgoingModelKey}), clearing stale per-model state`,
                    );
                    updateSessionMeta(db, sessionId, {
                        lastContextPercentage: 0,
                        lastInputTokens: 0,
                        observedSafeInputTokens: 0,
                        cacheAlertSent: false,
                        clearedReasoningThroughTag: 0,
                    });
                    clearHistorianFailureState(db, sessionId);
                    clearPersistedReasoningWatermark(db, sessionId);
                    // The emergency-drop watermark is keyed to the prior model's
                    // ceiling (contextLimit × executeThreshold), so re-evaluate the
                    // full tail. Clear overflow state only when it is also keyed to
                    // the prior model; a provider error may already have recorded a
                    // detected limit for the outgoing model before stale usage is reset.
                    clearEmergencyDropSample(db, sessionId);
                    if (preserveOutgoingOverflow) {
                        sessionLog(
                            sessionId,
                            `transform: preserving detected limit ${storedOverflow.detectedContextLimit} and overflow recovery for outgoing model ${outgoingModelKey}`,
                        );
                    } else {
                        clearDetectedContextLimit(db, sessionId);
                        clearEmergencyRecovery(db, sessionId);
                        forgetHistoryBoundaryRecovery(sessionId);
                    }
                    // Clear the in-memory usage map so loadContextUsage recomputes.
                    deps.contextUsageMap.delete(sessionId);
                    sessionMeta = {
                        ...sessionMeta,
                        lastContextPercentage: 0,
                        lastInputTokens: 0,
                        clearedReasoningThroughTag: 0,
                        observedSafeInputTokens: 0,
                        cacheAlertSent: false,
                    };
                }
            }
        }

        logTransformTiming(sessionId, "modelChangeDetection", tModelDetect);
        logTransformTiming(sessionId, "schedulerAndUsage", tModelDetect);
        const tFirstPass = performance.now();
        const isFirstTransformPassForSession = !loadedSessions.has(sessionId);
        loadedSessions.add(sessionId);

        // A refused turn cannot refresh provider usage. Reset only after new
        // history lands after that refusal; a healthy session keeps its reading.
        // Publishing a summary does not itself allow rewriting the cached prefix.
        // `persistedUsageBeforeResets` (captured above, before the model-change
        // clear too) holds the pre-reset usage that restart recovery and
        // protected-tail boundary sizing rely on.
        const earlyStateSnapshot = loadTransformPassStateSnapshot(db, sessionId);
        const historianFailureState = earlyStateSnapshot.historianFailure;

        const liveUsageBeforeReset = deps.contextUsageMap.get(sessionId);
        const usageResetAfterRefusal = shouldResetRefusedUsage(
            db,
            sessionId,
            sessionMeta,
            liveUsageBeforeReset,
        );
        if ((isFirstTransformPassForSession || usageResetAfterRefusal) && sessionMeta) {
            const persistedPct = sessionMeta.lastContextPercentage ?? 0;
            // Another process can reset stored counters while this process retains its provider sample.
            if (
                persistedPct > 0 ||
                (usageResetAfterRefusal &&
                    (sessionMeta.lastInputTokens > 0 || deps.contextUsageMap.has(sessionId)))
            ) {
                const resetPct = persistedPct || liveUsageBeforeReset?.usage.percentage || 0;
                sessionLog(
                    sessionId,
                    `transform: ${isFirstTransformPassForSession ? "first pass" : "refused turn recovery"} reset — percentage=${resetPct.toFixed(1)}% — clearing stale usage state`,
                );
                updateSessionMeta(db, sessionId, {
                    lastContextPercentage: 0,
                    lastInputTokens: 0,
                    // Do NOT clear compartmentInProgress here — runCompartmentPhase needs it
                    // to resume a historian run that was in progress when the process restarted.
                    // The compartment phase checks hasEligibleHistoryForCompartment() and either
                    // starts a new run or clears the flag if there's no eligible history.
                });
                // Do NOT clear historian failure state here — restart recovery uses it
                deps.contextUsageMap.delete(sessionId);
                // Update local sessionMeta copy so downstream checks don't use stale values
                sessionMeta = { ...sessionMeta, lastContextPercentage: 0, lastInputTokens: 0 };
            }
        }

        // Compute usage after the reset, falling back to the estimated size of
        // the outgoing request until a new provider reading arrives.
        let contextUsageEarly = loadContextUsage(
            deps.contextUsageMap,
            db,
            sessionId,
            contextUsagePassSnapshot(sessionMeta),
        );
        const providerReadingMissing =
            !(contextUsageEarly.inputTokens > 0) && !(contextUsageEarly.percentage > 0);

        let recoveryNoHeadEscapeActive = false;
        let emergencyRecoveryArmed = false;
        let overflowStateMutatedThisPass = false;
        let recoveryNoEligibleHeadCount =
            earlyStateSnapshot.protectedTail.recoveryNoEligibleHeadCount;
        let emergencyRecoveryOrigin: EmergencyRecoveryOrigin | null = null;
        const imageBudgetRecovery =
            !compactionOff &&
            earlyStateSnapshot.overflow.emergencyRecoveryOrigin === "image_budget_over_window";
        let usagePercentageSynthetic = false;
        // The host's input identity and, on a pass that starts with recovery
        // armed, the recovery state it starts from; a refused history cut
        // compares them with the state the pass ends on.
        const passInputKey = inputMessagesKey(messages);
        let recoveryStateKeyAtPassStart: string | null = null;
        // Overflow-triggered emergency recovery: if a prior provider response
        // included a context-overflow error, the event handler persisted
        // needs_emergency_recovery=1. On the very next transform pass we bump
        // the effective percentage to 95% so the existing emergency path
        // (abort + historian + aggressive drops) fires regardless of what
        // pressure math says. Without this, an overflow on a session whose
        // limit resolver over-reported the real limit would never enter the
        // emergency path — we'd just keep hitting the same overflow error.
        //
        // Compaction-off mode: the whole overflow/emergency machinery is
        // gated off — no proactive arming, no synthetic 95% bump, no
        // no-head escape notice. A persisted latch is cleared by the
        // off-transition, never consumed; overflow propagates to native
        // compaction instead.
        if (fullFeatureMode && !compactionOff) {
            try {
                // Proactive arm for a shrinking model switch (large->small
                // context). After switching to a smaller-context model, the
                // last-measured input (produced by the previous, larger model)
                // can already exceed the new model's hard cap. On this first pass
                // the pressure math still reads the OLD model's ratio (well under
                // threshold), so without this the oversized prompt is sent and
                // rejected, and recovery only arms on the NEXT pass from the
                // provider error. Detect it here: if the last input (measured on
                // a DIFFERENT model) exceeds the CURRENT model's catalog cap, the
                // next request will overflow, so arm recovery now and let the bump
                // below compact before the request goes out.
                //
                // Guards (each prevents a gratuitous compaction/cache bust):
                //  - DIFFERENT-model only: lastObservedModelKey !== current. A
                //    same-model "input > limit" is NOT an overflow: that input
                //    was already ACCEPTED under this model, so a now-smaller limit
                //    is cache regression (#179), not a real shrink.
                //  - getSdkContextLimit (NOT resolveTrustedContextLimit): the new
                //    model's catalog/auth cap only, never a detected-overflow
                //    limit. A stale unkeyed detected limit from the old model
                //    could otherwise read low and false-arm.
                //  - flag-only arm: never writes detected_context_limit from a
                //    catalog value (that would pin a stale-low cap).
                const armModel = deps.liveModelBySession?.get(sessionId);
                const armModelKey = deps.getModelKey?.(sessionId);
                const armSnapshot = persistedUsageBeforeResets;
                const lastMeasuredInput =
                    armSnapshot?.usage.inputTokens ?? sessionMeta?.lastInputTokens ?? 0;
                const lastMeasuredModelKey = armSnapshot?.lastObservedModelKey ?? null;
                const armCatalogLimit = armModel
                    ? getSdkContextLimit(armModel.providerID, armModel.modelID)
                    : undefined;
                if (
                    !sessionMeta?.isSubagent &&
                    armModel &&
                    typeof armCatalogLimit === "number" &&
                    armCatalogLimit > 0 &&
                    lastMeasuredInput > armCatalogLimit &&
                    // different-model guard: the prior input was measured on a
                    // model other than the one we're about to send to.
                    lastMeasuredModelKey != null &&
                    armModelKey != null &&
                    piModelRefToCanonical(lastMeasuredModelKey) !==
                        piModelRefToCanonical(armModelKey) &&
                    !earlyStateSnapshot.overflow.needsEmergencyRecovery
                ) {
                    sessionLog(
                        sessionId,
                        `transform: last input ${lastMeasuredInput} (model ${lastMeasuredModelKey}) exceeds new model ${armModelKey} catalog limit ${armCatalogLimit}; arming overflow recovery proactively for the shrinking switch`,
                    );
                    // Flag-only arm: undefined reportedLimit sets
                    // needs_emergency_recovery WITHOUT writing
                    // detected_context_limit.
                    dropSlot(sessionId, "overflow-recovery-arm");
                    recordOverflowDetected(
                        db,
                        sessionId,
                        undefined,
                        armModelKey,
                        "proactive_model_shrink",
                    );
                    // recordOverflowDetected does NOT reset the no-eligible-head
                    // count. A stale count from the prior model would make
                    // noHeadEscape (below) suppress the bump we just armed, so
                    // reset it for a fresh evaluation against the new model.
                    resetProtectedTailNoEligibleHead(db, sessionId);
                    recoveryNoEligibleHeadCount = 0;
                    overflowStateMutatedThisPass = true;
                }

                // A proactive arm is a deliberate write-after-read boundary. Only
                // that path re-reads; otherwise the pass uses its coherent snapshot.
                const overflowState = overflowStateMutatedThisPass
                    ? getOverflowState(db, sessionId)
                    : earlyStateSnapshot.overflow;
                if (overflowState.needsEmergencyRecovery) {
                    recoveryStateKeyAtPassStart = historyBoundaryRecoveryStateKey(
                        db,
                        sessionId,
                        passInputKey,
                    );
                }
                // Recovery armed because the history could not be cut stays idle
                // while the session is in the exact state an earlier recovery pass
                // ended on without making room: running it again would repeat that
                // pass, summarizer call included (see history-boundary-recovery.ts).
                const recoveryIdle =
                    overflowState.needsEmergencyRecovery &&
                    overflowState.emergencyRecoveryOrigin === "history_boundary_over_window" &&
                    isHistoryBoundaryRecoveryExhausted(sessionId, recoveryStateKeyAtPassStart);
                if (recoveryIdle) {
                    sessionLog(
                        sessionId,
                        "transform: recovery for an uncut history already ran on this exact state and made no room; idle until the conversation, its summaries or its dropped tool output change",
                    );
                }
                emergencyRecoveryArmed = overflowState.needsEmergencyRecovery && !recoveryIdle;
                emergencyRecoveryOrigin = recoveryIdle
                    ? null
                    : overflowState.emergencyRecoveryOrigin;
                if (contextUsageEarly.percentage < 80 && !overflowState.needsEmergencyRecovery) {
                    resetProtectedTailNoEligibleHead(db, sessionId);
                    recoveryNoEligibleHeadCount = 0;
                }
                const noHeadEscape =
                    overflowState.needsEmergencyRecovery &&
                    recoveryNoEligibleHeadCount >= RECOVERY_NO_HEAD_LIMIT;
                recoveryNoHeadEscapeActive = noHeadEscape;
                if (
                    overflowState.needsEmergencyRecovery &&
                    !recoveryIdle &&
                    contextUsageEarly.percentage < 95 &&
                    !noHeadEscape
                ) {
                    sessionLog(
                        sessionId,
                        `transform: bumping percentage to 95% due to overflow recovery flag (was ${contextUsageEarly.percentage.toFixed(1)}%, detectedLimit=${overflowState.detectedContextLimit || "unknown"})`,
                    );
                    contextUsageEarly = {
                        ...contextUsageEarly,
                        percentage: 95,
                    };
                    usagePercentageSynthetic = true;
                } else if (recoveryNoHeadEscapeActive && !recoveryIdle && deps.client) {
                    // Not while recovery is idle on an exhausted state: that pass
                    // ends in a refusal naming /ctx-flush, and this notice would
                    // contradict it.
                    void withoutSqliteTransformPass(() =>
                        sendStatusNotification(
                            deps.client,
                            sessionId,
                            "Magic Context can't compact yet — the recent history is a single in-progress block. Continuing; it will compact once the block completes. Run `/ctx-recomp` if this persists.",
                            runNotificationParams(sessionId) ?? {},
                        ),
                    );
                }
            } catch (error) {
                sessionLog(
                    sessionId,
                    "transform: overflow recovery state read failed:",
                    getErrorMessage(error),
                );
                // Without it a provider-overflow latch is not seen, so the
                // emergency drops that shrink an over-limit request never run.
                failPass("overflow-state-read-failure", error);
            }
        }
        if (imageBudgetRecovery) {
            // Subagents use the same latch for pressure, but not for history recovery.
            const refusedTokens = getImageBudgetRefusedInput(
                sessionId,
                deps.getModelKey?.(sessionId),
            );
            contextUsageEarly = {
                inputTokens: refusedTokens ?? contextUsageEarly.inputTokens,
                percentage: Math.max(95, contextUsageEarly.percentage),
            };
            usagePercentageSynthetic = true;
        }
        // Resolve the model's stable context limit directly so the history
        // budget does not depend on volatile live-usage percentage (which is 0
        // on the first pass after restart). Mirrors how the event handler
        // computes percentage — same (providerID, modelID) + detected-overflow
        // override from session_meta.
        //
        // Model resolution order: the in-memory live map (seeded above from the
        // visible message array) first, then a read-only OpenCode-DB recovery
        // (findLastAssistantModelFromOpenCodeDb) for the case where older
        // messages — including the last assistant tuple — are NOT in the visible
        // array (trimmed window). Without the DB fallback a compartmented
        // session could miss its model on a cold pass and fall back to 60K.
        //
        // We use resolveTrustedContextLimit (NOT resolveContextLimit): it
        // returns a limit only on a real models.dev hit or a detected-overflow
        // limit, and `undefined` for an unknown model. Passing the generic 128K
        // default for an unknown large-context model would shrink history below
        // what the live-usage back-derivation yields — so for unknown models we
        // deliberately fall through to the live-usage path inside the resolver.
        let modelForBudget = deps.liveModelBySession?.get(sessionId);
        if (!modelForBudget) {
            const recovered = currentOutgoingModel ?? recoveredBudgetModel;
            if (recovered) {
                modelForBudget = recovered;
                // Seed the live map so the scheduler / notification / sidebar
                // paths reuse it this process without re-hitting the DB.
                deps.liveModelBySession?.set(sessionId, recovered);
            }
        }
        // The served check reads the model this pass serves to after the pass.
        noteServedModel(sessionId, modelForBudget);
        // Single pass-local provider resolution for every empty-sentinel producer.
        // A cold pass may recover the model from OpenCode's DB above; hot passes hit
        // the live map. Reusing this value keeps cold/hot output identical and keeps
        // postprocess from making a divergent provider decision later in the pass.
        const resolvedProviderID = modelForBudget?.providerID;
        const refusedInputTokens =
            joinRetry?.unsentInputTokens ??
            takeProviderRefusedInputTokens(
                sessionId,
                modelForBudget
                    ? `${modelForBudget.providerID}/${modelForBudget.modelID}`
                    : undefined,
            );
        activeThinkingTurn ||= hasActiveAnthropicThinkingTurn(
            messages,
            resolvedProviderID,
            modelForBudget?.modelID,
        );
        const signedThinkingPrefixBound =
            activeThinkingTurn &&
            (isPrefixBoundThinkingModel(
                activeThinkingModel?.providerID,
                activeThinkingModel?.modelID,
            ) ||
                isPrefixBoundThinkingModel(resolvedProviderID, modelForBudget?.modelID));
        const canUseEmptySentinels = modelAcceptsEmptyContent(resolvedProviderID);
        const protectedThinkingMessages =
            activeThinkingTurn ||
            isAnthropicFamilyRoute(resolvedProviderID, modelForBudget?.modelID)
                ? latestAssistantTurnMessages(messages)
                : new Set<MessageLike>();
        const resolvedContextLimit = modelForBudget
            ? resolveTrustedContextLimit(modelForBudget.providerID, modelForBudget.modelID, {
                  db,
                  sessionID: sessionId,
              })
            : undefined;
        const windowGeometry = modelForBudget
            ? resolveContextWindowGeometry(modelForBudget.providerID, modelForBudget.modelID, {
                  db,
                  sessionID: sessionId,
              })
            : undefined;
        const hostEstimate = deps.hostInputEstimate?.(sessionId);
        // Text an OpenCode 2 host adds after this transform (its checkpoint
        // message wraps the history head); a recovery pass counts it too.
        const recoveryHostAddedTokens =
            typeof hostEstimate?.hostAddedTokens === "number" &&
            Number.isFinite(hostEstimate.hostAddedTokens) &&
            hostEstimate.hostAddedTokens > 0
                ? hostEstimate.hostAddedTokens
                : 0;
        const hostOverWindow =
            fullFeatureMode &&
            !compactionOff &&
            resolvedContextLimit !== undefined &&
            resolvedContextLimit > 0 &&
            hostEstimate !== undefined &&
            Number.isFinite(hostEstimate.tokens) &&
            Number.isFinite(hostEstimate.pressureTokens) &&
            hostEstimate.tokens > resolvedContextLimit;
        if (hostOverWindow) {
            // A host can add checkpoint text after this transform. Mark an
            // estimated over-window request as at least 100% pressure before
            // scheduling so it is reduced or refused, without treating the
            // estimate as provider-proven usage.
            contextUsageEarly = {
                inputTokens: Math.max(contextUsageEarly.inputTokens, hostEstimate.pressureTokens),
                percentage: Math.max(
                    100,
                    contextUsageEarly.percentage,
                    (hostEstimate.pressureTokens / resolvedContextLimit) * 100,
                ),
            };
            usagePercentageSynthetic = true;
        }
        // A session Magic Context holds no state for (no compartment and no
        // dropped tag yet) sends its raw history as is, so on its first pass in
        // this process the incoming messages are the request. Nothing else
        // measures that request before it goes out: the usage reading is reset
        // on a first pass, absent for a session never served, and on an
        // OpenCode 2 fork it is the parent's last reply. When the local count
        // is clearly over the model's window, the pass is put in the emergency
        // band, so the historian is started and awaited and the emergency drops
        // run, and the final check below refuses it if that was not enough.
        // Sessions with compartments or drops are not checked here: their
        // incoming array still holds the history and tool output the pass is
        // about to replace, so its size says nothing about the request.
        let unmanagedOverWindowPass = warmFitRetry ?? null;
        const unmanagedOverWindowCarried = unmanagedOverWindowSessions.has(sessionId);
        if (
            !warmFitRetry &&
            fullFeatureMode &&
            !compactionOff &&
            typeof resolvedContextLimit === "number" &&
            resolvedContextLimit > 0 &&
            (unmanagedOverWindowCarried ||
                (isFirstTransformPassForSession &&
                    getLastCompartmentEndMessage(db, sessionId) < 0 &&
                    getMaxDroppedTagNumber(db, sessionId) === 0))
        ) {
            try {
                const incoming = estimateFinalWireInputTokens({
                    messages,
                    systemPromptTokens: sessionMeta.systemPromptTokens,
                    providerID: modelForBudget?.providerID,
                    modelID: modelForBudget?.modelID,
                    agentName: runNotificationParams(sessionId)?.agent,
                    sessionId,
                });
                // The history alone, unscaled: system prompt and tool
                // definitions are not something this pass can reduce, and the
                // fit ratios the estimate applies for unknown models are upper
                // envelopes that would flag sessions that fit.
                const incomingTokens =
                    incoming.messageTokens.conversation + incoming.messageTokens.toolCall;
                // A session refused on an earlier pass stays in the emergency
                // band until a pass is served under the window. Its incoming
                // array can shrink below the margin without the request
                // fitting: on OpenCode 1 the host cuts the visible window at the
                // compaction marker the historian's publication placed, while
                // the system prompt and tool definitions stay as large as ever.
                if (
                    unmanagedOverWindowCarried ||
                    isClearlyOverWindow(incomingTokens, resolvedContextLimit)
                ) {
                    unmanagedOverWindowPass = {
                        tokens: incomingTokens,
                        limit: resolvedContextLimit,
                    };
                    unmanagedOverWindowSessions.add(sessionId);
                    const percentage = (incomingTokens / resolvedContextLimit) * 100;
                    sessionLog(
                        sessionId,
                        `transform: over-window first pass${unmanagedOverWindowCarried ? " (refused before; checked until a pass fits)" : ""}: the incoming history is about ${incomingTokens} tokens (${percentage.toFixed(1)}% of the ${resolvedContextLimit}-token window) and Magic Context has nothing to send in its place; treating the pass as at the emergency band so it is reduced or refused, never sent as is`,
                    );
                    contextUsageEarly = {
                        inputTokens: incomingTokens,
                        percentage: Math.max(95, percentage),
                    };
                    usagePercentageSynthetic = true;
                }
            } catch (error) {
                sessionLog(
                    sessionId,
                    `transform: over-window first-pass check could not estimate the incoming history: ${getErrorMessage(error)}`,
                );
            }
        }
        if (warmFitRetry) {
            contextUsageEarly = {
                inputTokens: warmFitRetry.tokens,
                percentage: (warmFitRetry.tokens / warmFitRetry.limit) * 100,
            };
            usagePercentageSynthetic = true;
        }
        const emergencyUsagePercentageEarly = usagePercentageSynthetic
            ? Math.max(95, contextUsageEarly.percentage)
            : windowGeometry?.usableHard && contextUsageEarly.inputTokens > 0
              ? (contextUsageEarly.inputTokens / windowGeometry.usableHard) * 100
              : contextUsageEarly.percentage;
        const currentModelKeyForBoundary = deps.getModelKey?.(sessionId);
        const providerProvenLimitForRecovery =
            earlyStateSnapshot.overflow.needsEmergencyRecovery &&
            earlyStateSnapshot.overflow.emergencyRecoveryOrigin === "provider_overflow" &&
            typeof currentModelKeyForBoundary === "string" &&
            currentModelKeyForBoundary.length > 0 &&
            earlyStateSnapshot.overflow.detectedContextLimit > 0 &&
            piModelRefToCanonical(
                earlyStateSnapshot.overflow.detectedContextLimitModelKey ?? "",
            ) === piModelRefToCanonical(currentModelKeyForBoundary)
                ? earlyStateSnapshot.overflow.detectedContextLimit
                : undefined;
        const providerProvenInputForRecovery = persistedUsageBeforeResets?.usage.inputTokens;
        const thresholdContextLimit =
            resolvedContextLimit && resolvedContextLimit > 0
                ? resolvedContextLimit
                : contextUsageEarly.percentage > 0
                  ? contextUsageEarly.inputTokens / (contextUsageEarly.percentage / 100)
                  : undefined;
        // OpenCode 2 can reach the selected model's first pass without a usage
        // reading, so the ordinary context-limit resolver may not have run yet.
        if (modelForBudget && getHarness() === "opencode2") {
            logCatalogModelLimitIssues(
                modelForBudget.providerID,
                modelForBudget.modelID,
                thresholdContextLimit,
            );
        }
        const executeThresholdDetail = resolveExecuteThresholdDetail(
            deps.executeThresholdPercentage ?? 65,
            currentModelKeyForBoundary,
            65,
            {
                tokensConfig: deps.executeThresholdTokens,
                contextLimit: thresholdContextLimit,
                sessionId,
            },
        );
        const effectiveExecuteThresholdPercentage = executeThresholdDetail.percentage;
        sessionLog(
            sessionId,
            `transform threshold: model=${currentModelKeyForBoundary ?? "unknown"} matchedModel=${executeThresholdDetail.matchedKey ?? "scalar"} mode=${executeThresholdDetail.mode} threshold=${effectiveExecuteThresholdPercentage}% proactiveFloor=${getProactiveCompartmentTriggerPercentage(effectiveExecuteThresholdPercentage)}%`,
        );
        const { forceMaterializationPercentage } = escalationBands(
            effectiveExecuteThresholdPercentage,
        );
        // Prefix-bound thinking models hold prefix changes only right after heavy
        // reasoning, only below the cap and never in the force band; every other
        // pass busts as on any other model and strips the turn's signed thinking
        // when it does. The force band is read from the reading the postprocess
        // phase will read unless a priced pass sizes it below (then the cap and
        // the force band are checked again against the sized reading).
        let holdProseRatio: number | undefined;
        const signedThinkingHold: SignedThinkingHoldDecision | null = signedThinkingPrefixBound
            ? decideSignedThinkingHold({
                  messages,
                  usagePercentage: contextUsageEarly.percentage,
                  executeThresholdPercentage: effectiveExecuteThresholdPercentage,
                  refusedInputTokens,
                  forceBandPressure: forceBandConfirmed({
                      percentage: contextUsageEarly.percentage,
                      fromEstimate: hostOverWindow,
                      forceMaterializationPercentage,
                      compactionOff,
                  }),
                  // The session's frozen calibration, read without adopting a new one.
                  estimateTextTokens: (text) => {
                      holdProseRatio ??= sessionDecisionCalibration(db, sessionId).proseRatio;
                      return estimateTokens(text) * holdProseRatio;
                  },
              })
            : null;
        // A prefix-bound model binds every signed thinking block to the request's
        // tools. When they changed since the session's last pass on this model,
        // the kept thinking is invalid: the pass releases it (no hold, every
        // signed block stripped in postprocess) and rides the cache loss the
        // changed tools already cause.
        const requestToolsFingerprint =
            modelForBudget &&
            isPrefixBoundThinkingModel(modelForBudget.providerID, modelForBudget.modelID)
                ? deps.getRequestToolsFingerprint?.(sessionId)
                : undefined;
        const requestToolsRelease: RequestToolsRelease | undefined =
            modelForBudget && requestToolsFingerprint
                ? evaluateRequestToolsRelease({
                      db,
                      sessionId,
                      modelKey: `${modelForBudget.providerID}/${modelForBudget.modelID}`,
                      fingerprint: requestToolsFingerprint,
                  })
                : undefined;
        const requestToolsChanged = requestToolsRelease?.change != null;
        // Compaction-off has no bust permission, so nothing could strip a turn
        // whose prefix changes (a memory fold still re-renders
        // m[0] there). It keeps the blanket hold for every open signed turn, as
        // before the hold was bounded; it has no history reclaim for the hold to
        // delay.
        activeThinkingPrefixHold =
            !requestToolsChanged &&
            signedThinkingPrefixBound &&
            (compactionOff || signedThinkingHold?.held === true);
        freezeM0M1 ||= activeThinkingPrefixHold;
        const originalForThinkingFit = takeSignedThinkingFitSnapshot({
            sessionId,
            entryOrder: entryOrderForThinkingFit,
            held: activeThinkingPrefixHold,
            activeAnthropicThinkingTurn: activeThinkingTurn,
            compactionOff,
        });
        // The provider refused the last request for its size, so this pass knows
        // how much has to go. Drop old tool output first and wait for the
        // historian only if that is not enough. The pass edits the messages in
        // place, so keep a copy to run it again from in that case; without one it
        // waits right away.
        let joinRetryInput: MessageLike[] | undefined;
        if (
            refusedInputTokens !== undefined &&
            !joinRetry &&
            !warmFitRetry &&
            canRunCompartments &&
            !imageBudgetRecovery &&
            contextUsageEarly.percentage >= BLOCK_UNTIL_DONE_PERCENTAGE
        ) {
            try {
                joinRetryInput = cloneWithHiddenInfo(entryOrderForThinkingFit);
            } catch (error) {
                sessionLog(
                    sessionId,
                    `transform: could not copy the pass input (${getErrorMessage(error)}); waiting for the historian before the emergency drop`,
                );
            }
        }
        const prefixHoldLogKey = signedThinkingHold
            ? `${currentTurnId}:${signedThinkingHold.reason}:${signedThinkingHold.heavyStepsBack ?? "none"}`
            : freezeM0M1
              ? `${currentTurnId}:directory`
              : null;
        if (prefixHoldLogKey !== null && prefixHoldLogTurnIds.get(sessionId) !== prefixHoldLogKey) {
            prefixHoldLogTurnIds.set(sessionId, prefixHoldLogKey);
            if (signedThinkingHold) {
                sessionLog(
                    sessionId,
                    `signed thinking hold: held=${signedThinkingHold.held} reason=${signedThinkingHold.reason} heavyStepsBack=${signedThinkingHold.heavyStepsBack ?? "none"} heavyStepTokens=${signedThinkingHold.heavyStepTokens} usage=${contextUsageEarly.percentage.toFixed(1)}% cap=${signedThinkingHold.capPercentage}%`,
                );
            }
            if (freezeM0M1) {
                const reason = activeThinkingPrefixHold
                    ? compactionOff
                        ? "active thinking turn in compaction-off mode (prefix-bound model)"
                        : "recent heavy reasoning in the active thinking turn (prefix-bound model)"
                    : "session directory unresolved";
                sessionLog(
                    sessionId,
                    `m[0]/m[1] frozen: ${reason}; replaying the frozen prefix and deferring any rebuild`,
                );
            }
        }
        const persistedUsageFreshForBoundary =
            persistedUsageBeforeResets &&
            Date.now() - persistedUsageBeforeResets.updatedAt <= 10 * 60 * 1000 &&
            (persistedUsageBeforeResets.lastObservedModelKey === null ||
                currentModelKeyForBoundary === undefined ||
                piModelRefToCanonical(persistedUsageBeforeResets.lastObservedModelKey) ===
                    piModelRefToCanonical(currentModelKeyForBoundary)) &&
            (resolvedContextLimit === undefined ||
                persistedUsageBeforeResets.lastUsageContextLimit === 0 ||
                persistedUsageBeforeResets.lastUsageContextLimit === resolvedContextLimit)
                ? persistedUsageBeforeResets.usage
                : null;
        const boundaryUsageForProtectedTail = persistedUsageFreshForBoundary ?? contextUsageEarly;
        const boundaryUsageSource = persistedUsageFreshForBoundary ? "persisted" : "live";
        // A provider rejection proves emergency pressure even when the last
        // measured request was small. Only quota admission uses that proof;
        // the boundary still protects history according to the stored usage.
        const drainBudgetUsagePercentage =
            emergencyRecoveryArmed && emergencyRecoveryOrigin === "provider_overflow"
                ? Math.max(BLOCK_UNTIL_DONE_PERCENTAGE, contextUsageEarly.percentage)
                : undefined;
        const reportDrainSkip =
            drainBudgetUsagePercentage === undefined
                ? undefined
                : reportProviderRecoveryDrainSkip(sessionId);

        // A cold-pass usage reset must not hide the last matched usable window.
        // For catalog-absent models, rendering against the 60K default here would
        // manufacture a larger baseline, then force a shrink on the next pass.
        // A newly resolved live/catalog/overflow limit always takes precedence.
        const historyContextLimit =
            resolvedContextLimit ??
            (currentModelKeyForBoundary &&
            persistedUsageBeforeResets?.lastObservedModelKey &&
            piModelRefToCanonical(currentModelKeyForBoundary) ===
                piModelRefToCanonical(persistedUsageBeforeResets.lastObservedModelKey) &&
            persistedUsageBeforeResets.lastUsageContextLimit > 0
                ? persistedUsageBeforeResets.lastUsageContextLimit
                : undefined);
        const memoryProjectDirectory = compartmentDirectory || process.cwd();
        const renderOptions = createM0RenderOptions(
            deps,
            contextUsageEarly,
            currentModelKeyForBoundary,
            historyContextLimit,
            deps.memoryConfig?.enabled
                ? resolveProjectIdentityForSession(memoryProjectDirectory, deps.allowHomeProject)
                : undefined,
        );
        const { historyBudgetTokens, projectPath: projectIdentity } = renderOptions;
        // Whether this request sends its history as the m[0]/m[1] pair. The
        // postprocess phase applies the same rule to the same values. A session
        // whose project directory is unknown gets the legacy text instead.
        const servesHistoryPair =
            (!!projectIdentity || !!sessionDirectory) && (fullFeatureMode || compactionOff);
        // Ceiling for the tiered emergency drop = contextLimit × executeThreshold%
        // (the usable working ceiling, NOT scaled by history_budget_percentage).
        // Resolve the limit the same way resolveHistoryBudgetTokens does: prefer
        // the model's stable limit, else back-derive from live usage. The
        // emergency drop only fires at the derived force band, where percentage is reliably high,
        // so the back-derivation is sound (it would only be unreliable at the
        // percentage=0 cold start, which is far below the trigger). Undefined
        // when neither is available → emergency drop skips, 95% block backstops.
        const emergencyCeilingLimit = thresholdContextLimit ?? 0;
        const emergencyCeilingTokens =
            Number.isFinite(emergencyCeilingLimit) && emergencyCeilingLimit > 0
                ? Math.floor(emergencyCeilingLimit * (effectiveExecuteThresholdPercentage / 100))
                : undefined;
        // A session whose provider reports no usage has no reading here, so its
        // execute decision reads the local count of the last request it served.
        // The count is a percentage of the same limit a provider reading uses
        // (the trusted context limit, which reserves room for output), so such a
        // session reaches the execute threshold at the same request size as one
        // that reports usage.
        //
        // Only the scheduler reads this count, but an execute decision has a
        // further effect: with no provider reading, the priced-pass sizing below
        // counts this pass's own request, and every later pressure check on the
        // pass reads that sized reading. A reading that only a local count
        // produced takes the force ride, runs the tiered emergency tool drop and
        // lifts the signed-thinking hold only at 95% or more. Below 95% the
        // execute pass keeps its own bounded rebuild (see the postprocess
        // phase), so queued drops are not stranded until then.
        const localReadingWindow = resolvedContextLimit ?? windowGeometry?.usableSoft;
        const localReadingModelKey = modelForBudget
            ? `${modelForBudget.providerID}/${modelForBudget.modelID}`
            : undefined;
        const schedulerUsage = localWireReadings.schedulerUsage({
            sessionId,
            providerUsage: contextUsageEarly,
            providerReadingMissing,
            modelKey: localReadingModelKey,
            usableWindow: localReadingWindow,
        });
        if (schedulerUsage !== contextUsageEarly && !compactionOff) {
            sessionLog(
                sessionId,
                `transform: no provider usage reading; the execute decision reads the local count of the last served request percentage=${schedulerUsage.percentage.toFixed(1)} inputTokens=${schedulerUsage.inputTokens}`,
            );
        }
        // Compaction-off: drop scheduling is gated off — the scheduler never
        // approves an execute pass, so no pending-op drain, heuristic cleanup,
        // age sweep or smart drop can fire, and the execute-only
        // lastResponseTime watermark write below stays quiet too.
        //
        // The first pass after a process restart cleared the saved reading
        // above. When that reading was taken on this model and window and is at
        // or above the execute threshold, the scheduler decides from it instead:
        // the work is already owed (see firstPassExecuteReading). Only the
        // scheduler sees it; every other check on this pass keeps the cleared
        // reading, and the priced-pass sizing below does not adopt it.
        const liveModelForSavedReading = deps.liveModelBySession?.get(sessionId);
        const savedReadingForExecute =
            isFirstTransformPassForSession && !usageResetAfterRefusal && !compactionOff
                ? firstPassExecuteReading({
                      persisted: persistedUsageBeforeResets,
                      currentModelKey:
                          currentModelKeyForBoundary ??
                          (liveModelForSavedReading
                              ? `${liveModelForSavedReading.providerID}/${liveModelForSavedReading.modelID}`
                              : undefined),
                      contextLimit: resolvedContextLimit,
                      lastResponseTime: sessionMeta.lastResponseTime,
                      executeThresholdPercentage: effectiveExecuteThresholdPercentage,
                      passPercentage: contextUsageEarly.percentage,
                  })
                : null;
        // The saved reading is needed only when the reading the scheduler would
        // otherwise see defers. When that reading already executes, the pass is
        // an ordinary execute pass, decided and logged exactly as before. This
        // extra call is unlogged; an error here leaves the saved reading unused,
        // and the call below logs it.
        let clearedReadingDefers = false;
        if (savedReadingForExecute) {
            try {
                clearedReadingDefers =
                    deps.scheduler.shouldExecute(
                        sessionMeta,
                        schedulerUsage,
                        undefined,
                        sessionId,
                        deps.getModelKey?.(sessionId),
                        resolvedContextLimit,
                    ) === "defer";
            } catch {
                clearedReadingDefers = false;
            }
        }
        const schedulerReadsSavedReading = savedReadingForExecute !== null && clearedReadingDefers;
        if (schedulerReadsSavedReading) {
            sessionLog(
                sessionId,
                `transform: first pass after restart: saved reading ${savedReadingForExecute.percentage.toFixed(1)}% is at or above the ${effectiveExecuteThresholdPercentage}% execute threshold; the scheduler decides from it, every other pressure check keeps the cleared reading`,
            );
        }
        const schedulerDecision = compactionOff
            ? ("defer" as const)
            : resolveSchedulerDecision(
                  deps.scheduler,
                  sessionMeta,
                  schedulerReadsSavedReading ? savedReadingForExecute : schedulerUsage,
                  sessionId,
                  deps.getModelKey?.(sessionId),
                  resolvedContextLimit,
              );
        const hardFitLimit = windowGeometry?.usableHard ?? resolvedContextLimit;
        // A new user paste may outrun the previous provider reading. The byte
        // sample only selects passes to size after replay; it does not change
        // the scheduler's pressure reading.
        // Tool-loop steps and execute passes keep their existing fit paths.
        const warmAppendFit =
            schedulerDecision === "defer" &&
            !compactionOff &&
            !isFirstTransformPassForSession &&
            !unmanagedOverWindowPass &&
            hardFitLimit !== undefined &&
            hardFitLimit > contextUsageEarly.inputTokens &&
            appendedTailMayExceedWindow(messages, contextUsageEarly.inputTokens, hardFitLimit)
                ? { limit: hardFitLimit, input: structuredClone(entryOrderForThinkingFit) }
                : undefined;
        // True only when the saved reading turned a deferred pass into an
        // execute pass.
        const executeFromSavedReading =
            schedulerReadsSavedReading && schedulerDecision === "execute";
        const schedulerDeferReason =
            schedulerDecision === "defer" ? ("scheduler_defer" as const) : null;
        // Capture explicit history refresh immediately before the first
        // prepareCompartmentInjection consumer and before any drain. This is a
        // per-pass local, not shared deps state: concurrent transforms must not
        // overwrite each other's explicit/deferred attribution.
        //
        // A frozen m[0]/m[1] pass neither sees nor consumes a history refresh:
        // rebuilding history would move the trim past the frozen baseline.
        const historyRefreshExplicitBeforePrepare =
            !freezeM0M1 && deps.historyRefreshSessions.has(sessionId);
        const deferredHistoryWasPendingAtPassStart =
            !freezeM0M1 && deferredHistoryRefreshSessions.has(sessionId);
        // Signed-thinking protection can end after history preparation, and
        // reducers can remove the assistant that marks the summarized boundary.
        // Retain the input message order so delivery and the next request both
        // remove the same summary-covered messages even if that row disappears.
        const prefixTrimSourceOrder = capturePrefixTrimSourceOrder(messages);
        const earlyActiveRunBlocksMaterialization =
            (getActiveCompartmentRun(sessionId) !== undefined ||
                sessionMeta.compartmentInProgress) &&
            contextUsageEarly.percentage < forceMaterializationPercentage;
        const canConsumeDeferredEarly = canConsumeDeferredOnThisPass({
            schedulerDecision,
            contextPercentage: contextUsageEarly.percentage,
            justAwaitedPublication: false,
            activeRunBlocksMaterialization: earlyActiveRunBlocksMaterialization,
            forceMaterializationPercentage,
        });
        const consumingDeferredEarly =
            canConsumeDeferredEarly && deferredHistoryWasPendingAtPassStart;
        const isCacheBusting = historyRefreshExplicitBeforePrepare || consumingDeferredEarly;
        const notificationParams = runNotificationParams(sessionId) ?? {};
        const boundaryContextLimit =
            resolvedContextLimit && resolvedContextLimit > 0
                ? resolvedContextLimit
                : emergencyCeilingLimit > 0
                  ? emergencyCeilingLimit
                  : contextUsageEarly.percentage > 0
                    ? Math.round(
                          contextUsageEarly.inputTokens / (contextUsageEarly.percentage / 100),
                      )
                    : 128_000;
        const boundaryExecuteThreshold = resolveExecuteThreshold(
            deps.executeThresholdPercentage ?? 65,
            deps.getModelKey?.(sessionId),
            65,
            {
                tokensConfig: deps.executeThresholdTokens,
                contextLimit: boundaryContextLimit,
            },
        );
        let _boundarySnapshotCache: ProtectedTailBoundarySnapshot | null | undefined;
        if (fullFeatureMode && !compactionOff)
            maintainExecuteFloorMark(
                db,
                sessionId,
                currentTurnId,
                boundaryUsageForProtectedTail.percentage < boundaryExecuteThreshold,
            );
        const getRunnableBoundaryForCompartment = (
            emergencyTailScale?: 0.5 | 0.25,
        ): ProtectedTailBoundarySnapshot | null => {
            if (!canRunCompartments) return null;
            if (_boundarySnapshotCache === undefined || emergencyTailScale) {
                const snapshot = host.hostProtectedTailBoundary({
                    db,
                    sessionId: resolvedSessionId,
                    mode: "transform-force",
                    contextLimit: boundaryContextLimit,
                    executeThresholdPercentage: boundaryExecuteThreshold,
                    usage: boundaryUsageForProtectedTail,
                    usageSource: boundaryUsageSource,
                    emergencyTailScale,
                    recovery: emergencyRecoveryArmed,
                    protectedTailMeta: earlyStateSnapshot.protectedTail,
                });
                if (emergencyTailScale) return snapshot;
                _boundarySnapshotCache = snapshot;
            }
            return _boundarySnapshotCache;
        };
        const getEligibleHistoryForCompartment = (): boolean => {
            const snapshot = getRunnableBoundaryForCompartment();
            if (snapshot !== null && hasRunnableCompartmentWindow(snapshot)) return true;
            if (process.env.NODE_ENV === "test" && !emergencyRecoveryArmed) {
                return hasRunnableCompartmentWindow(
                    createDefaultBoundarySnapshotForTests(sessionId),
                );
            }
            return false;
        };
        const startRecoveryRun = (onReady?: () => void): boolean => {
            if (
                isHistorianDrainBudgetSpent({
                    db,
                    sessionId,
                    contextLimit: boundaryContextLimit,
                    executeThresholdPercentage: boundaryExecuteThreshold,
                    usagePercentage: boundaryUsageForProtectedTail.percentage,
                    recoveryUsagePercentage: drainBudgetUsagePercentage,
                    reportSkip: reportDrainSkip,
                })
            )
                return false;
            if (
                !canRunCompartments ||
                (!deps.client && !deps.hiddenCompletionExecutor) ||
                getActiveCompartmentRun(sessionId)
            )
                return false;
            const prepareRecoveryBoundary = (): ProtectedTailBoundarySnapshot | null => {
                const scale = emergencyUsagePercentageEarly >= 95 ? 0.25 : 0.5;
                const recoveryBoundary = (
                    scale?: 0.5 | 0.25,
                ): ProtectedTailBoundarySnapshot | null => {
                    const snapshot = getRunnableBoundaryForCompartment(scale);
                    return snapshot
                        ? {
                              ...snapshot,
                              recovery:
                                  emergencyRecoveryArmed || emergencyUsagePercentageEarly >= 95,
                          }
                        : null;
                };
                let boundarySnapshot = recoveryBoundary();
                if (!boundarySnapshot || !hasRunnableCompartmentWindow(boundarySnapshot)) {
                    boundarySnapshot = recoveryBoundary(scale);
                }
                if (
                    process.env.NODE_ENV === "test" &&
                    !emergencyRecoveryArmed &&
                    (!boundarySnapshot || !hasRunnableCompartmentWindow(boundarySnapshot))
                ) {
                    const legacyTestSnapshot = createDefaultBoundarySnapshotForTests(sessionId);
                    if (hasRunnableCompartmentWindow(legacyTestSnapshot)) {
                        boundarySnapshot = legacyTestSnapshot;
                    }
                }
                if (!boundarySnapshot || !hasRunnableCompartmentWindow(boundarySnapshot))
                    return null;
                onReady?.();
                return boundarySnapshot;
            };
            const urgent = emergencyUsagePercentageEarly >= 95;
            const boundarySnapshot = urgent ? prepareRecoveryBoundary() : undefined;
            if (urgent && !boundarySnapshot) return false;

            updateSessionMeta(db, sessionId, { compartmentInProgress: true });
            startCompartmentAgent(
                {
                    client: deps.client,
                    hiddenCompletionExecutor: deps.hiddenCompletionExecutor,
                    isHistorianInstanceDisposed: deps.isHistorianInstanceDisposed,
                    historianDisposalSignal: deps.historianDisposalSignal,
                    compactionMarkerStrategy: deps.compactionMarkerStrategy,
                    db,
                    sessionId,
                    historianChunkTokens:
                        historianRun?.chunkTokens ?? deps.getHistorianChunkTokens?.() ?? 20_000,
                    boundarySnapshot: boundarySnapshot ?? undefined,
                    drainBudgetUsagePercentage,
                    reportDrainSkip,
                    language: deps.language,
                    recoveryTriggerReason: emergencyRecoveryArmed
                        ? "overflow_recovery"
                        : urgent
                          ? "emergency_95"
                          : "startup_recovery",
                    currentContextLimit: boundaryContextLimit,
                    historyBudgetTokens,
                    historianTimeoutMs: historianRun?.timeoutMs ?? deps.historianTimeoutMs,
                    model: historianRun?.model ?? deps.historianModel,
                    fallbackModels: historianRun?.fallbackModels ?? deps.fallbackModels,
                    directory: compartmentDirectory,
                    fallbackModelId,
                    getNotificationParams: () => notificationParams,
                    experimentalUserMemories:
                        historianRun?.userMemoriesEnabled ?? deps.experimentalUserMemories,
                    userObservationsRequested:
                        historianRun?.userObservationsRequested ?? deps.userObservationsRequested,
                    experimentalTemporalAwareness: deps.experimentalTemporalAwareness,
                    historianTwoPass: historianRun?.twoPass ?? deps.historianTwoPass,
                    historianExpandTools: historianRun?.expandTools ?? deps.historianExpandTools,
                    // Issue #44: gate historian-driven memory promotion so users
                    // who disable the feature actually see no memories created.
                    memoryEnabled: deps.memoryConfig?.enabled,
                    memoryInjectionBudgetTokens: deps.memoryConfig?.injectionBudgetTokens,
                    memoryProjectPath: projectIdentity ?? null,
                    autoPromote: historianRun?.autoPromote ?? deps.memoryConfig?.autoPromote,
                    ensureProjectRegistered: deps.ensureProjectRegistered,
                    // Historian publication invalidates the injection cache AND
                    // changes compartments/facts that render into message[0]. We
                    // signal:
                    //   - deferredHistoryRefreshSessions: rebuilds only when a
                    //     materializing pass can consume history + drops together.
                    //   - deferredMaterializationSessions: queues drops that
                    //     historian published until heuristics actually run.
                    // We deliberately do NOT signal systemPromptRefreshSessions —
                    // historian doesn't change disk-backed adjuncts (docs/profile/
                    // key-files), so re-reading them would burn IO for nothing.
                    preserveInjectionCacheUntilConsumed: true,
                    onCompartmentStatePublished: (sid) => {
                        deferredHistoryRefreshSessions.add(sid);
                        deferredMaterializationSessions.add(sid);
                        deps.onHistoryPublished?.(sid);
                    },
                },
                undefined,
                urgent ? undefined : prepareRecoveryBoundary,
            );
            return true;
        };

        if (
            fullFeatureMode &&
            !compactionOff &&
            historianFailureState.failureCount > 0 &&
            emergencyUsagePercentageEarly >= 95 &&
            !joinRetry &&
            !recoveryNoHeadEscapeActive
        ) {
            const emergencyPercentage = contextUsageEarly.percentage.toFixed(1);
            const recoveryStarted = startRecoveryRun();
            // If recovery can't start because there is no eligible pre-tail
            // history to compact, the runner no-op that normally counts this
            // condition never fires. Count it here too so a genuinely in-progress
            // tail can escape the abort loop after a bounded number of passes;
            // keep recovery armed so compaction still happens once the arc closes.
            if (!recoveryStarted && !getEligibleHistoryForCompartment()) {
                const noHeadSnapshot =
                    getRunnableBoundaryForCompartment(
                        emergencyUsagePercentageEarly >= 95 ? 0.25 : 0.5,
                    ) ?? getRunnableBoundaryForCompartment();
                if (noHeadSnapshot) {
                    recordHighPressureNoEligibleHead(db, noHeadSnapshot);
                }
                sessionLog(
                    sessionId,
                    "transform: emergency recovery remains armed — no complete eligible head before protected tail",
                );
            }
            sessionLog(
                sessionId,
                `EMERGENCY: historian recovery requested at ${emergencyPercentage}%, failures: ${historianFailureState.failureCount}`,
            );
        } else if (
            fullFeatureMode &&
            !compactionOff &&
            isFirstTransformPassForSession &&
            historianFailureState.failureCount > 0
        ) {
            startRecoveryRun(() => {
                sessionLog(
                    sessionId,
                    `transform: historian recovery triggered on session load after ${historianFailureState.failureCount} failure(s)`,
                );
                if (deps.client) {
                    void withoutSqliteTransformPass(() =>
                        sendStatusNotification(
                            deps.client,
                            sessionId,
                            `## Historian recovery\n\nHistorian previously failed ${historianFailureState.failureCount} time(s), so Magic Context is retrying history comparting immediately after restart.`,
                            notificationParams,
                        ),
                    );
                }
            });
        }

        logTransformTiming(sessionId, "emergencyRecoveryBlock", tFirstPass);

        if (deps.memoryConfig?.enabled) {
            maybeSendProjectIdentityWarning(
                deps,
                sessionId,
                memoryProjectDirectory,
                notificationParams,
            );
        }
        // Session-scoped project identity for note-nudge and auto-search, which
        // must target the SESSION's project — not the launch cwd. `deps.projectPath`
        // is resolved once at hook init from the launch directory; on
        // `opencode -s <id>` started from a different repo it points at the wrong
        // project, so note nudges and auto-search would query the launch project's
        // notes/memories. Reuse the memory identity when memory is enabled
        // (identical value, no extra resolve); otherwise resolve from the session
        // directory, falling back to the launch identity only when unavailable.
        // resolveProjectIdentity is per-directory cached, so the common case
        // (session dir == launch dir) costs nothing extra.
        const sessionProjectIdentity =
            projectIdentity ??
            (sessionDirectory
                ? resolveProjectIdentityForSession(sessionDirectory, deps.allowHomeProject)
                : deps.projectPath);
        const sessionIdentityForBinding = sessionDirectory
            ? resolveProjectIdentityForSession(sessionDirectory, deps.allowHomeProject)
            : undefined;
        if (sessionDirectory) {
            maybeSendProjectIdentityWarning(deps, sessionId, sessionDirectory, notificationParams);
        }
        // Keep the marker lookup in the same identity vocabulary that Rust authority
        // setup used: memory-enabled projects use their MC identity, never a raw path.
        // Scheduling only starts background recovery; this transform continues normally.
        const authorityProjectPath =
            (deps.memoryConfig?.enabled ? projectIdentity : undefined) ??
            deps.projectPath ??
            sessionProjectIdentity;
        if (authorityProjectPath) {
        }
        // Persist only host-resolved session bindings. The launch-directory
        // fallback keeps transforms non-fatal, but storing it as ownership would
        // let a transient SDK failure permanently mis-scope chunk backfills.
        // Guarded to fire once per (session, identity) in this process so the
        // hot path carries no per-pass DB write once the binding is recorded.
        if (
            sessionIdentityForBinding &&
            sessionDirectoryResolvedFromHost &&
            recordedSessionProjectIdentity.get(sessionId) !== sessionIdentityForBinding
        ) {
            observeSessionProjectBinding(
                db,
                sessionId,
                sessionIdentityForBinding,
                sessionDirectory,
                (notice) => {
                    if (deps.hostProjectBindingNotice)
                        deps.hostProjectBindingNotice(sessionId, notice);
                    else {
                        void withoutSqliteTransformPass(() =>
                            sendStatusNotification(
                                deps.client,
                                sessionId,
                                `## Project memory warning\n\n${notice}`,
                                notificationParams,
                            ),
                        );
                    }
                },
            );
            recordedSessionProjectIdentity.set(sessionId, sessionIdentityForBinding);
        }

        // Historian trigger decision — relocated here from the message.updated
        // event handler. The event handler has no message array, so it re-read
        // the session tail from opencode.db on EVERY streaming delta (~186ms of
        // synchronous SQLite per event on a large session, freezing the event
        // loop and making parallel hooks like tool.definition measure seconds).
        // The transform already receives the post-compaction-marker tail —
        // the exact eligible window — as parsed objects, so the inspection runs
        // from memory with zero opencode.db reads (live-verified byte-identical
        // boundary on every decision field before the cutover). Cadence is
        // once per LLM request (this hook) instead of per streaming delta,
        // which is when the decision inputs actually change. Runs here because
        // `messages` is still the clean pre-injection, pre-mutation tail.
        // On shouldFire we set the flag AND mutate the local sessionMeta so
        // runCompartmentPhase starts the historian in this same pass (the same
        // pass it would have started under the event-handler flow). The
        // resolved boundary snapshot is handed through so the phase doesn't
        // re-resolve it.
        // Tag load-scoping floor: derived once per pass from the raw wire ids and
        // reused by the trigger's tag scans (below) AND the tagger initFromDb
        // (later). Computed here — NOT inside the trigger from inMemoryTail —
        // because the trigger's in-memory tail is gated on the compaction-marker
        // anchor and bails (undefined) post-restart / during marker-drain lag;
        // the floor only needs the leading wire ids, which are always present, so
        // deriving it here keeps both tag scans scoped on every pass (those
        // anchor-miss passes were the residual ~90ms full-scan regression).
        const taggerFloor = compactionOff ? 0 : deriveTaggerLoadFloor(messages, sessionId, db);
        // Floor 0 means no scoped lower bound above the safety margin: a tagless
        // head or an early tag number can both cause it. BOTH tag scans
        // (tagger initFromDb + the trigger's token scans) fall back to the full
        // ~O(session) load. On a large session that's the ~70ms compartmentTrigger
        // we are trying to avoid, so surface it as a one-line health signal rather
        // than letting it hide as silent latency.
        const tagFloorMode =
            compactionOff || messages.length === 0
                ? "inactive"
                : taggerFloor === 0
                  ? "fallback"
                  : "scoped";
        if (
            diagnosticStateChanged(sessionId, "tag-floor", tagFloorMode) &&
            tagFloorMode !== "inactive"
        ) {
            sessionLog(
                sessionId,
                taggerFloor === 0
                    ? `tag floor: 0 (full-scan fallback) — no scoped floor above the safety margin across ${messages.length} msgs`
                    : `tag floor: ${taggerFloor} (scoped load)`,
            );
        }

        const ownerRatio = sessionDecisionCalibration(db, sessionId).proseRatio;
        // A background historian run may be waiting for a worker to read exact
        // message ordinals for its boundary check. Count this pass against that
        // wait so the run gives up after a bounded number of passes (see
        // EXACT_ORDINAL_READ_DEFER_PASS_CAP). Reads nothing and changes no output.
        noteTransformPassForExactOrdinalReads(sessionId);
        // Do not await after snapshotting usage, model limits and protected-tail
        // state: the trigger must use that same decision state. The earlier owner
        // preparation waited at most 250ms. Recheck its digest here; if a peer
        // invalidated it, warm it again and defer the trigger until the next pass.
        void prewarmTagOwners(db, sessionId, ownerRatio);
        const tagOwnersReady = isTagOwnerSummaryReady(db, sessionId, ownerRatio);
        let triggerBoundarySnapshot: ProtectedTailBoundarySnapshot | undefined;
        let dropProjectionEmergency = contextUsageEarly.percentage >= 95;
        // The historian decision runs before tagMessages builds mutation targets.
        // Reuse the previous applyPendingOperations eligibility only for identical
        // host input bytes, persisted thinking omissions and protection settings.
        const dropProjectionKey = () =>
            pendingDropEligibilityKey(db, sessionId, lkgInput, {
                currentTurnId,
                model: modelForBudget,
                protectedTokens: deps.protectedTokens,
                protectedTokenTierOverrides: deps.protectedTokenTierOverrides,
                protectedTools: deps.protectedTools,
                keepReasoningTokens: deps.keepReasoningTokens,
                usableSoft: windowGeometry?.usableSoft ?? boundaryContextLimit,
                emergency: dropProjectionEmergency,
                clearedReasoningThroughTag: sessionMeta?.clearedReasoningThroughTag,
            });
        if (
            fullFeatureMode &&
            !compactionOff &&
            historianRunnable &&
            !joinRetry &&
            tagOwnersReady &&
            !sessionMeta.compartmentInProgress
        ) {
            const tTrigger = performance.now();
            try {
                const inMemoryTail = buildTriggerInMemoryTail(
                    db,
                    sessionId,
                    extractInMemoryMessageViews(messages),
                );
                const triggerResult = checkCompartmentTrigger(
                    db,
                    sessionId,
                    sessionMeta,
                    boundaryUsageForProtectedTail,
                    sessionMeta.lastContextPercentage,
                    boundaryExecuteThreshold,
                    deriveTriggerBudget(boundaryContextLimit, boundaryExecuteThreshold),
                    resolveKeepReasoningTokens(
                        deps.keepReasoningTokens,
                        currentModelKeyForBoundary,
                    ),
                    historianRun?.commitClusterTrigger ?? deps.commitClusterTrigger,
                    undefined,
                    boundaryContextLimit,
                    inMemoryTail,
                    taggerFloor,
                    {
                        providerID: resolvedProviderID,
                        budgetCutoff: projectOpencodeReasoningBudgetCutoff(
                            db,
                            sessionId,
                            messages,
                            resolveKeepReasoningTokens(
                                deps.keepReasoningTokens,
                                currentModelKeyForBoundary,
                            ),
                            sessionMeta.clearedReasoningThroughTag,
                            sessionDecisionCalibration(db, sessionId).proseRatio,
                        ),
                    },
                    {
                        hardFold: false,
                        force:
                            contextUsageEarly.percentage >= forceMaterializationPercentage &&
                            (contextUsageEarly.percentage >= 95 ||
                                getEmergencyInputSample(db, sessionId) === 0),
                        explicitFlush: hasExplicitRefreshRequest(
                            deps.pendingMaterializationSessions,
                            sessionId,
                        ),
                        publishedHistory: isCacheBusting,
                        // The same gate postprocess applies. First render is not
                        // known yet, so a held pass is credited no ride here
                        // unless it is under emergency pressure.
                        permission: {
                            signedThinkingHold: activeThinkingPrefixHold,
                            firstRender: false,
                            emergency:
                                contextUsageEarly.percentage >= forceMaterializationPercentage,
                        },
                    },
                    pendingDropEligibility.read(sessionId, dropProjectionKey()),
                    schedulerDecision === "execute",
                    drainBudgetUsagePercentage,
                    reportDrainSkip,
                );
                if (triggerResult.shouldFire) {
                    sessionLog(
                        sessionId,
                        `compartment trigger: firing (reason=${triggerResult.reason})`,
                    );
                    updateSessionMeta(db, sessionId, { compartmentInProgress: true });
                    sessionMeta.compartmentInProgress = true;
                    triggerBoundarySnapshot = triggerResult.boundarySnapshot;
                }
            } catch (error) {
                recordCompartmentTriggerError(passOutcome, sessionId, error);
            }
            logTransformTiming(sessionId, "compartmentTrigger", tTrigger);
        }

        let pendingCompartmentInjection: PreparedCompartmentInjection | null = null;
        const restoredAfterId = deps.restoredAfterSummaryBoundary?.(sessionId);
        const restoredBoundaryDiagnostic: RestoredBoundaryDiagnostic | undefined = restoredAfterId
            ? { restoredAfterId, expectedAbsence: false }
            : undefined;
        let rebuiltHistoryFromInitialPrepare = false;
        let hiddenMessagesAtCompactionSeam: MessageLike[] = [];
        let trimmedMessagesAtCompactionBoundary: MessageLike[] = [];
        const messagesBeforeInitialPrepare =
            isCacheBusting && deferredHistoryWasPendingAtPassStart ? [...messages] : null;
        // Compaction-off bypasses compartment-history preparation entirely,
        // even when historical compartment rows exist: no <session-history>
        // render, no raw-tail trim, no boundary splice, no marker write.
        // Memory/docs surfaces materialize independently through the
        // zero-compartment m[0]/m[1] path in postprocess.
        if (rendersCompartmentHistory(reducedMode, compactionOff)) {
            const tInj = performance.now();
            pendingCompartmentInjection = prepareCompartmentInjection(
                db,
                sessionId,
                messages,
                isCacheBusting,
                coveredHostInstructions,
                projectIdentity,
                deps.memoryConfig?.injectionBudgetTokens,
                deps.experimentalTemporalAwareness,
                sessionMeta.cachedM0TrimBoundaryId === undefined
                    ? undefined
                    : {
                          hasCachedM0: sessionMeta.cachedM0Bytes !== null,
                          boundary: sessionMeta.cachedM0TrimBoundaryId,
                          partial: sessionMeta.cachedM0TrimBoundaryPartial ?? true,
                      },
                restoredBoundaryDiagnostic,
                servesHistoryPair,
            );
            if (messagesBeforeInitialPrepare) {
                const skippedVisibleMessages =
                    pendingCompartmentInjection?.skippedVisibleMessages ?? 0;
                trimmedMessagesAtCompactionBoundary = messagesBeforeInitialPrepare.slice(
                    0,
                    skippedVisibleMessages,
                );
                hiddenMessagesAtCompactionSeam = selectHiddenMessagesAtCompactionSeam(
                    messagesBeforeInitialPrepare,
                    skippedVisibleMessages,
                );
            }
            logTransformTiming(sessionId, "prepareCompartmentInjection", tInj);

            // ── Drain historyRefreshSessions (one-shot semantics) ──
            // The injection rebuild — the only consumer of this signal in
            // the messages-transform path — has now run. Future defer
            // passes within the same TTL window MUST hit the cached
            // injection result so the Anthropic prompt-cache prefix
            // stays stable. The captured local `isCacheBusting` const
            // above retains its value for downstream background-compressor
            // gating, so this drain doesn't affect later behavior in this
            // pass — only future passes.
            //
            // This is the core of the Oracle 2026-04-26 fix: the previous
            // single-set design left the flush flag alive whenever
            // compartmentRunning blocked heuristics, so every defer pass
            // re-fired prepareCompartmentInjection with isCacheBusting=true
            // and burned cache reuse for nothing.
            if (isCacheBusting) {
                // Cache-busting pass invoked prepareCompartmentInjection. Treat
                // this as a history rebuild regardless of whether the prepare
                // returned a populated injection — even a null result (no
                // compartments yet) consumes the deferred-history signal
                // because the next pass will get a fresh prepare. The
                // separate `compartmentInjectionRebuiltFromDb` flag (plan v6)
                // exposes the narrower "real rebuild happened" signal to
                // postprocess for the marker-drain decision.
                rebuiltHistoryFromInitialPrepare = true;
            }
            if (historyRefreshExplicitBeforePrepare) {
                deps.historyRefreshSessions.delete(sessionId);
            }
        }

        // The refused request was tagged by the pass that sent it, so every tag
        // created below belongs to what was added since.
        const newestRefusedTag =
            refusedInputTokens === undefined
                ? undefined
                : (joinRetry?.newestCountedTag ?? getMaxTagNumberBySession(db, sessionId));
        let targets = new Map<number, TagTarget>();
        // ──────────────────────────────────────────────────────────────────────

        let reasoningByMessage = new Map<
            MessageLike,
            { type: string; thinking?: string; text?: string }[]
        >();
        let messageTagNumbers = new Map<MessageLike, number>();
        let batch: { finalize: () => void } | null = null;
        let hasRecentReduceCall = false;
        // Replay before tagging. New choices wait for the independently priced
        // rebuild permission in postprocess; a cut never recomputes an old gap.
        let temporalObservedDecisions: ReadonlyMap<string, string> | undefined;
        if (deps.experimentalTemporalAwareness && !compactionOff) {
            const tTemporal = performance.now();
            temporalObservedDecisions = observeTemporalDecisions(
                db,
                sessionId,
                temporalCandidates ?? new Map(),
                (ids) => readServedTemporalDecisions(db, sessionId, "opencode", ids),
                temporalReplayIds,
            );
            const injected = injectTemporalMarkers(messages, temporalObservedDecisions);
            if (injected > 0) {
                sessionLog(sessionId, `temporal: injected ${injected} gap markers`);
            }
            logTransformTiming(sessionId, "injectTemporalMarkers", tTemporal);
        }

        // One gate for persisted caveman replay, shared with the tagger so a legacy
        // foreign tag is served compressed exactly when the replay below runs.
        const replaysCaveman =
            !reducedMode && !compactionOff && deps.cavemanTextCompression?.enabled === true;
        let taggingSucceeded = false;
        let recoveryBatch: { finalize: () => void } | null = null;
        let recoveryNormalized = false;
        let recoveryReleased = false;
        const untaggedReplayTailServed =
            !!recovery.prefix ||
            (untaggedReplayIds.size > 0 &&
                messages.some((message) => untaggedReplayIds.has(message.info.id ?? "")));
        const releaseRecoveryReplay = untaggedReplayTailServed
            ? () => {
                  recoveryReleased = true;
              }
            : undefined;
        const normalizeRecoveryTail = untaggedReplayTailServed
            ? () => {
                  if (recoveryNormalized) return;
                  recoveryReleased = true;
                  const tail = messages.filter((message) =>
                      untaggedReplayIds.has(message.info.id ?? ""),
                  );
                  const tagged = tagMessages(sessionId, tail, deps.tagger, db, {
                      skipPrefixInjection: !ctxReduceCallable,
                      servedMessages: messages,
                      normalizeRestoredAssistantText: deps.normalizeRestoredAssistantText,
                      refreshSourceContents: deps.refreshSourceContents?.(sessionId),
                      foreignTextParts,
                      replaysCaveman,
                  });
                  for (const [number, target] of tagged.targets) targets.set(number, target);
                  for (const [message, parts] of tagged.reasoningByMessage)
                      reasoningByMessage.set(message, parts);
                  for (const [message, number] of tagged.messageTagNumbers)
                      messageTagNumbers.set(message, number);
                  recoveryBatch = tagged.batch;
                  recoveryNormalized = true;
              }
            : undefined;
        // Compaction-off mode: the tagger writes ZERO tag rows and emits no
        // §N§ prefixes (spec #266 decision #6). Every consumer of the tag
        // walk's outputs (drops, heuristics, nudges, caveman, flushed-status
        // replay) is itself gated off in this mode, so the whole walk is
        // skipped — no rows, no prefixes, no commit scan. Flip-back
        // self-heals: the tagger lazily mints on first observation of
        // untagged wire content once this gate reopens.
        if (!compactionOff) {
            try {
                const t0 = performance.now();
                const tInitFromDb = performance.now();
                // taggerFloor was derived once above (before the trigger block) and is
                // reused here so the tagger map and the trigger's tag scans scope to
                // the identical live-wire floor.
                deps.tagger.initFromDb(sessionId, db, taggerFloor);
                logTransformTiming(sessionId, "tag.initFromDb", tInitFromDb);
                // Skip §N§ prefix injection only when ctx_reduce is unavailable in
                // this session's tool allow-list. Subagents with the tool DO get
                // prefixes now — they self-manage tool bloat. DB tag records are
                // maintained either way so heuristics and drops continue to work;
                // only the agent-visible prefix is gated.
                const skipPrefixInjection = !ctxReduceCallable;
                // History preparation trims a prefix before the compaction marker is
                // written later in this pass. OpenCode uses that new marker to build
                // the next request, where rows hidden only from this transform can
                // return. Tag the pre-trim objects now so persisted drops mutate them
                // and postprocess can save their empty-sentinel decisions. Ordinary
                // passes keep the smaller post-trim walk.
                const messagesForTagging =
                    messagesBeforeInitialPrepare && hiddenMessagesAtCompactionSeam.length > 0
                        ? messagesBeforeInitialPrepare
                        : messages;
                const canAdoptScopedToolSweep = isCacheBusting || canConsumeDeferredEarly;
                // A pass that may not change bytes and has not adopted yet
                // cannot pick a sweep from a default: which array this session
                // was last served decides it. The resolver runs at finalize,
                // where both candidate arrays exist.
                const scopedToolSweep = useScopedToolSweep(db, sessionId, canAdoptScopedToolSweep)
                    ? true
                    : createPreAdoptionToolSweepResolver(db, sessionId);
                const result = tagMessages(
                    sessionId,
                    untaggedReplayIds.size > 0
                        ? messagesForTagging.filter(
                              (message) => !untaggedReplayIds.has(message.info.id ?? ""),
                          )
                        : messagesForTagging,
                    deps.tagger,
                    db,
                    {
                        skipPrefixInjection,
                        scopedToolSweep,
                        servedMessages: messages,
                        normalizeRestoredAssistantText: deps.normalizeRestoredAssistantText,
                        refreshSourceContents: deps.refreshSourceContents?.(sessionId),
                        foreignTextParts,
                        replaysCaveman,
                    },
                );
                targets = result.targets;
                if (thinkingRecovery.restore)
                    restoreLatestTurnOriginals = captureLatestTurnOriginals(messages);
                reasoningByMessage = result.reasoningByMessage;
                messageTagNumbers = result.messageTagNumbers;
                batch = {
                    finalize: () => {
                        result.batch?.finalize();
                        recoveryBatch?.finalize();
                    },
                };
                // The forced call skeleton beside reasoning protects Anthropic
                // signed turns from merging (issue 423). Other routes have no
                // such rule, so their drops remove the whole pair. An unknown
                // provider keeps the protective skeleton.
                if (
                    resolvedProviderID &&
                    !isAnthropicFamilyRoute(resolvedProviderID, modelForBudget?.modelID)
                ) {
                    for (const target of targets.values()) {
                        if (target.requiresToolArcSkeleton) target.requiresToolArcSkeleton = false;
                    }
                }
                hasRecentReduceCall = result.hasRecentReduceCall;
                observeCommitNudgeTransition(sessionId, result.hasRecentCommit, !fullFeatureMode);
                logTransformTiming(sessionId, "tagMessages", t0);
                taggingSucceeded = true;
            } catch (error) {
                sessionLog(
                    sessionId,
                    "transform tag persistence failed; not serving this pass:",
                    error,
                );
                // Drop in-memory tagger state for this session so the next pass
                // re-loads from the DB. Without this, a stale counter or stale
                // assignments map can keep producing the same UNIQUE collision
                // turn after turn until the process restarts. With the DB-
                // authoritative allocation in tagger.assignTag, a fresh load
                // typically self-heals in one pass.
                try {
                    deps.tagger.cleanup(sessionId);
                } catch (cleanupError) {
                    sessionLog(sessionId, "tagger cleanup after failure threw:", cleanupError);
                }
                // Without tag targets none of the session's persisted drops,
                // truncations, reasoning clears or caveman rewrites can be
                // replayed, so this pass would send the conversation unreduced.
                // A busy writer goes to the storage-busy path; any other error
                // (a UNIQUE collision, for example) is refused the same way.
                failPass("tagging-persistence-failure", error);
            }
        }

        // Load only the tag subsets each consumer can act on:
        //   activeTags          → heuristic cleanup, nudger and caveman replay.
        //                         Caveman further filters to visible message tags
        //                         with persisted compression depth > 0.
        //   targetsSliceTags    → applyFlushedStatuses: dropped visible targets
        //                         only, using the dropped-tag partial index.
        //   maxDroppedTagNumber → watermark via a single MAX() aggregate.
        // Fetching active/compacted rows again for status replay would hydrate
        // the whole visible window just to discard those rows in its drop gate.
        const t1 = performance.now();
        const activeTags = compactionOff ? [] : getActiveTagsBySession(db, sessionId);
        logTransformTiming(sessionId, "getActiveTagsBySession", t1, `count=${activeTags.length}`);

        const t1b = performance.now();
        const targetTagNumbers = [...targets.keys()];
        const targetsSliceTags = compactionOff
            ? []
            : getDroppedTagsByNumbers(db, sessionId, targetTagNumbers);
        logTransformTiming(
            sessionId,
            "getDroppedTagsByNumbers",
            t1b,
            `targets=${targetTagNumbers.length} fetched=${targetsSliceTags.length}`,
        );

        const recoveryBeforePostprocess = recovery.prefix
            ? snapshotRecoveryMessages(messages)
            : undefined;
        let didMutateFromFlushedStatuses = false;
        // Only run mutation stages when tagging succeeded. With targets={}
        // applyFlushedStatuses can't drive any of the persisted drops/
        // truncates/source restores it's responsible for, and running it
        // anyway risks fanning out partial work that can't be undone on the
        // next pass. Skip it cleanly so the session enters the next pass
        // with consistent state and the next initFromDb refresh re-binds
        // tags from the DB.
        if (taggingSucceeded) {
            try {
                const t2 = performance.now();
                didMutateFromFlushedStatuses = applyFlushedStatuses(
                    sessionId,
                    db,
                    targets,
                    targetsSliceTags,
                );
                logTransformTiming(sessionId, "applyFlushedStatuses", t2);
                batch?.finalize();
                logTransformTiming(sessionId, "batchFinalize:flushed", t2);
            } catch (error) {
                sessionLog(sessionId, "transform failed applying flushed statuses:", error);
                // The replay mutates messages as it goes and has no rollback, so
                // some persisted drops may be applied and others not.
                failPass("flushed-status-failure", error);
            }
        }

        const t3 = performance.now();
        // Empty text part sentinels are safe only for canonical Anthropic, where
        // OpenCode filters them before the wire. Other providers keep native
        // structural parts so an empty text block cannot break tool adjacency.
        const strippedStructuralNoise =
            canUseEmptySentinels && !compactionOff ? stripStructuralNoise(messages) : 0;
        logTransformTiming(
            sessionId,
            "stripStructuralNoise",
            t3,
            `strippedParts=${strippedStructuralNoise}`,
        );

        // Tagging restores pristine source on every request, so replay persisted
        // caveman compression even when no new cleanup is allowed. Replay it before
        // inline-reasoning removal: compression would otherwise bring back thinking
        // that an earlier request removed. Fresh cleanup uses the same ordering.
        if (replaysCaveman) {
            const tCavemanReplay = performance.now();
            const replayedCaveman = replayCavemanCompression(sessionId, db, targets, activeTags);
            if (replayedCaveman > 0) {
                sessionLog(sessionId, `caveman replay: re-applied ${replayedCaveman} text tags`);
            }
            logTransformTiming(sessionId, "replayCavemanCompression", tCavemanReplay);
        }

        // Replay persisted reasoning clearing on EVERY pass (including defer).
        // This ensures reasoning cleared on a previous cache-busting pass stays cleared
        // even when OpenCode rebuilds messages fresh from its own DB.
        const persistedReasoningWatermark = sessionMeta?.clearedReasoningThroughTag ?? 0;
        if (persistedReasoningWatermark > 0 && !compactionOff) {
            const tReplay = performance.now();
            // Typed reasoning replay is canonical-Anthropic-only, matching the
            // clearOldReasoning WRITE gate (transform-postprocess-phase.ts). The
            // watermark can outlive a provider switch (anthropic → proxy), so
            // gating the replay on the CURRENT provider prevents re-applying
            // "[cleared]" reasoning text onto a non-canonical Claude proxy wire.
            // Inline-thinking replay stays provider-independent — it strips
            // literal <thinking> tags from text, never typed reasoning parts.
            const replayed = canUseEmptySentinels
                ? replayClearedReasoning(
                      messages,
                      reasoningByMessage,
                      messageTagNumbers,
                      persistedReasoningWatermark,
                  )
                : 0;
            const replayedInline = replayStrippedInlineThinking(
                messages,
                messageTagNumbers,
                persistedReasoningWatermark,
                !canUseEmptySentinels,
            );
            if (replayed > 0 || replayedInline > 0) {
                sessionLog(
                    sessionId,
                    `reasoning replay: cleared=${replayed} inlineStripped=${replayedInline} (watermark=${persistedReasoningWatermark})`,
                );
            }
            logTransformTiming(sessionId, "replayReasoningClearing", tReplay);
        }

        const t4 = performance.now();
        // `clearOldReasoning` replays `[cleared]` as native reasoning text for all
        // providers. Only Anthropic may replace those shells with empty text
        // sentinels; other providers can forward the empty part to the wire.
        const strippedClearedReasoning =
            canUseEmptySentinels && !compactionOff ? stripClearedReasoning(messages) : 0;
        logTransformTiming(
            sessionId,
            "stripClearedReasoning",
            t4,
            `strippedParts=${strippedClearedReasoning}`,
        );

        // Watermark = highest dropped tag_number for this session. Backed by
        // the partial index `idx_tags_dropped_session_tag_number` (migration
        // v8) so SQLite resolves this with a single backward index seek
        // instead of the full-array scan we used to do here.
        const watermark = getMaxDroppedTagNumber(db, sessionId);

        let contextUsage = contextUsageEarly;
        const rawGetNotifParams = runNotificationParams;
        // The sizing input for the request this pass will serve, for counting
        // only, before the postprocess phase builds the real one (see
        // servedRequestForSizing). Two callers use it: the sizing of a pass the
        // provider has not measured (below the compartment phase) and the
        // recovery chain's fit check.
        const pricedPassSizingInputFor = (
            messagesToSize: readonly MessageLike[],
            options: {
                meta: SessionMeta;
                hardSignals?: M0HardSignals;
                headFolds: boolean;
                reasoning: PricedPassSizingInput["reasoning"];
            },
        ): PricedPassSizingInput => {
            const servesHead = servesHistoryPair;
            const prefixBoundModel = isPrefixBoundThinkingModel(
                modelForBudget?.providerID,
                modelForBudget?.modelID,
            );
            return {
                db,
                sessionId,
                messages: messagesToSize,
                messageTagNumbers,
                head: servesHead
                    ? {
                          db,
                          sessionId,
                          state: options.meta as M0M1State,
                          projectDirectory: sessionDirectory,
                          ...renderOptions,
                          hardSignals: options.hardSignals,
                          compactionOff,
                      }
                    : undefined,
                headFolds: options.headFolds,
                coveredInstructions:
                    deps.storeGeneration === "v2" && servesHead && !compactionOff
                        ? coveredHostInstructions
                        : [],
                replayedRemovals: {
                    providerID: resolvedProviderID,
                    wholePartRemoval: (!canUseEmptySentinels || prefixBoundModel) && !compactionOff,
                    bindingStrips: !compactionOff,
                },
                reasoning: options.reasoning,
            };
        };
        // On a pass in overflow or model-shrink recovery, the compartment phase
        // asks after each historian publication whether the request a fold would
        // now send fits under the 95% line of this model's window, and keeps
        // summarizing while it does not. The count is the served-request count
        // of that fold: the head it renders from the compartments published so
        // far, the history after the newest compartment as the raw tail, plus
        // the text an OpenCode 2 host adds after this transform. Reasoning the
        // pass may clear is counted in, so the count can read high and the
        // chain run one more chunk, never low. It never decides whether the
        // request is sent: the final check before sending counts the real
        // request.
        const recoveryChainWindow = windowGeometry?.usableHard ?? resolvedContextLimit;
        // The compartment phase does not replace the session record it reads.
        const recoveryChainMeta = sessionMeta;
        const projectRecoveryRequest =
            fullFeatureMode &&
            !compactionOff &&
            emergencyRecoveryArmed &&
            emergencyRecoveryOrigin !== null &&
            typeof recoveryChainWindow === "number" &&
            recoveryChainWindow > 0
                ? (): RecoveryFitProjection => {
                      const served = servedRequestForSizing(
                          pricedPassSizingInputFor(
                              rawTailAfterNewestCompartment(db, sessionId, messages),
                              { meta: recoveryChainMeta, headFolds: true, reasoning: undefined },
                          ),
                          // A recovery pass is at 95%, so it may rewrite its prefix.
                          { editsWholePrefix: !activeThinkingPrefixHold, clearsReasoning: false },
                      );
                      const estimate = estimateFinalWireInputTokens({
                          messages: served,
                          systemPromptTokens: recoveryChainMeta.systemPromptTokens,
                          providerID: modelForBudget?.providerID,
                          modelID: modelForBudget?.modelID,
                          agentName: notificationParams.agent,
                          sessionId,
                      });
                      return {
                          tokens:
                              (estimate.pressureTokens ?? estimate.tokens) +
                              recoveryHostAddedTokens,
                          lineTokens: recoveryLineTokens(recoveryChainWindow),
                      };
                  }
                : undefined;
        const tCompartmentPhase = performance.now();
        const compartmentPhase = await runCompartmentPhase({
            hiddenCompletionExecutor: deps.hiddenCompletionExecutor,
            isHistorianInstanceDisposed: deps.isHistorianInstanceDisposed,
            historianDisposalSignal: deps.historianDisposalSignal,
            compactionMarkerStrategy: deps.compactionMarkerStrategy,
            canRunCompartments,
            fullFeatureMode,
            compactionOff,
            historianRunnable,
            sessionMeta,
            contextUsage,
            boundaryContextLimit,
            boundaryExecuteThresholdPercentage: boundaryExecuteThreshold,
            boundaryUsage: boundaryUsageForProtectedTail,
            drainBudgetUsagePercentage,
            reportDrainSkip,
            boundaryUsageSource,
            preResolvedBoundarySnapshot: triggerBoundarySnapshot,
            projectRecoveryRequest,
            deferJoin: joinRetryInput !== undefined,
            resumeJoin: joinRetry?.run,
            resolveRecoveryBoundary: (emergencyTailScale) =>
                host.hostProtectedTailBoundary({
                    db,
                    sessionId: resolvedSessionId,
                    mode: "transform-force",
                    contextLimit: boundaryContextLimit,
                    executeThresholdPercentage: boundaryExecuteThreshold,
                    usage: boundaryUsageForProtectedTail,
                    usageSource: boundaryUsageSource,
                    emergencyTailScale,
                }),
            client: deps.client,
            db,
            sessionId,
            resolvedSessionId,
            historianChunkTokens:
                historianRun?.chunkTokens ?? deps.getHistorianChunkTokens?.() ?? 20_000,
            historyBudgetTokens,
            language: deps.language,
            historianTimeoutMs: historianRun?.timeoutMs ?? deps.historianTimeoutMs,
            historianModel: historianRun?.model ?? deps.historianModel,
            historianContextLimit: historianRun?.contextLimit ?? deps.historianContextLimit,
            historianMaxOutputTokens: historianRun
                ? historianRun.maxOutputTokens
                : deps.historianMaxOutputTokens,
            fallbackModels: historianRun?.fallbackModels ?? deps.fallbackModels,
            compartmentDirectory,
            messages,
            coveredInstructions: coveredHostInstructions,
            pendingCompartmentInjection,
            servesHistoryPair,
            restoredBoundaryDiagnostic,
            fallbackModelId,
            projectPath: projectIdentity,
            injectionBudgetTokens: deps.memoryConfig?.injectionBudgetTokens,
            getNotificationParams: rawGetNotifParams
                ? () => rawGetNotifParams(sessionId)
                : undefined,
            // The compressor needs to know if this is a safe pass to run on.
            // Scheduler "execute" passes are safe for compressor (they already bust cache
            // via pending ops); snapshot-drain keeps same-pass compressor signals safe.
            safeForBackgroundCompression:
                historianRunnable && (isCacheBusting || schedulerDecision === "execute"),
            deferredHistoryRefreshSessions,
            experimentalUserMemories:
                historianRun?.userMemoriesEnabled ?? deps.experimentalUserMemories,
            userObservationsRequested:
                historianRun?.userObservationsRequested ?? deps.userObservationsRequested,
            experimentalTemporalAwareness: deps.experimentalTemporalAwareness,
            historianTwoPass: historianRun?.twoPass ?? deps.historianTwoPass,
            historianExpandTools: historianRun?.expandTools ?? deps.historianExpandTools,
            // Issue #44: forward memory gating so the normal historian path
            // (not just the recovery path above) honors memory.enabled and
            // memory.auto_promote.
            memoryEnabled: deps.memoryConfig?.enabled,
            autoPromote: historianRun?.autoPromote ?? deps.memoryConfig?.autoPromote,
            ensureProjectRegistered: deps.ensureProjectRegistered,
            // See startRecoveryRun above for the full rationale —
            // historian/recomp publication signals history rebuild +
            // pending materialization, but NOT system-prompt adjuncts.
            onCompartmentStatePublished: (sid) => {
                deferredHistoryRefreshSessions.add(sid);
                deferredMaterializationSessions.add(sid);
                deps.onHistoryPublished?.(sid);
            },
        });
        pendingCompartmentInjection = compartmentPhase.pendingCompartmentInjection;
        const awaitedCompartmentRun = compartmentPhase.awaitedCompartmentRun;
        const compartmentInProgress = compartmentPhase.compartmentInProgress;
        sessionMeta = { ...sessionMeta, compartmentInProgress };
        logTransformTiming(sessionId, "compartmentPhase", tCompartmentPhase);

        // Layer-B fallback (#264): the injection stayed degraded and no durable
        // compartment boundary is visible, so there was no safe re-anchor splice.
        // Queue a fresh materialization so the baseline is re-cut on the next
        // bust instead of the session silently looping in degraded mode.
        if (pendingCompartmentInjection?.needsFreshMaterialization) {
            requestPendingMaterialization(
                deps.pendingMaterializationSessions,
                sessionId,
                "boundary_repair",
            );
            deferredMaterializationSessions.add(sessionId);
        }

        // HARD-bust signals for the m[0]/m[1] materialization decision capture
        // provider-side cache eviction, such as a model switch or system-block
        // change. The TTL idle window is passed along for logs only: an expired
        // cache with unchanged bytes never folds. Only OpenCode 2 supplies a definition
        // hash from the session's request; the process-global names fingerprint
        // stays attribution-only on OpenCode 1. When system.transform
        // follows messages.transform (OpenCode 1), systemHash is the persisted
        // last-turn hash. The system hook then adopts a change on the request that
        // first carries it (see system-prompt-hash.ts), so the next pass does not
        // fold on it and the provider rewrites its cache once, not twice.
        const hardModel = deps.liveModelBySession?.get(sessionId);
        const hardModelKey = hardModel ? `${hardModel.providerID}/${hardModel.modelID}` : "";
        const hardToolSetHash = deps.getToolSetHash?.(sessionId) ?? "";
        const hardSystemHash =
            typeof sessionMeta.systemPromptHash === "string" ? sessionMeta.systemPromptHash : "";
        const hardCacheExpired = computeHardCacheExpired(
            sessionMeta.cacheTtl,
            sessionMeta.lastResponseTime,
            Date.now(),
            (error) => {
                passOutcome.record("invalid-cache-ttl-fallback");
                sessionLog(sessionId, "invalid cache_ttl; using the 5m default:", error);
            },
        );
        const m0HardSignals = {
            systemHash: hardSystemHash,
            toolSetHash: hardToolSetHash,
            toolDefinitionsHash: deps.getToolDefinitionsHash?.(sessionId),
            modelKey: hardModelKey,
            cacheExpired: hardCacheExpired,
            lastResponseTime: sessionMeta.lastResponseTime,
            ...(hostCompaction ? { hostCompaction } : {}),
        };

        const lateActiveRunBlocksMaterialization =
            getActiveCompartmentRun(sessionId) !== undefined &&
            contextUsageEarly.percentage < forceMaterializationPercentage;
        const canConsumeDeferredLate = canConsumeDeferredOnThisPass({
            schedulerDecision,
            contextPercentage: contextUsageEarly.percentage,
            justAwaitedPublication: compartmentPhase.justAwaitedPublication,
            activeRunBlocksMaterialization: lateActiveRunBlocksMaterialization,
            forceMaterializationPercentage,
        });
        const wasEmergencyBlock =
            contextUsageEarly.percentage >= forceMaterializationPercentage &&
            compartmentPhase.justAwaitedPublication;
        const historyRebuiltThisPass = wasEmergencyBlock
            ? compartmentPhase.rebuiltHistoryThisPass
            : rebuiltHistoryFromInitialPrepare || compartmentPhase.rebuiltHistoryThisPass;

        const protectionFoldWillBust =
            !freezeM0M1 &&
            servesHistoryPair &&
            mustMaterialize({
                db,
                sessionId,
                state: sessionMeta,
                projectDirectory: sessionDirectory,
                ...renderOptions,
                hardSignals: m0HardSignals,
            }).value;
        const pricedBeyondExecute = (canConsumeDeferred: boolean) =>
            isCacheBusting ||
            contextUsage.percentage >= forceMaterializationPercentage ||
            deps.pendingMaterializationSessions.has(sessionId) ||
            (canConsumeDeferred && deferredMaterializationSessions.has(sessionId)) ||
            protectionFoldWillBust;
        const protectionCacheBustingPass =
            !compactionOff &&
            (schedulerDecision === "execute" || pricedBeyondExecute(canConsumeDeferredLate));
        // An execute decision that only the first pass's saved reading produced
        // prices this pass like any execute pass, but the pass is not sized from
        // that reading below: the sizing feeds the force band and the emergency
        // drop, which must not act on a reading taken before the restart. A pass
        // also priced for another reason is sized exactly as before.
        const sizeAsPricedPass = executeFromSavedReading
            ? pricedBeyondExecute(
                  canConsumeDeferredOnThisPass({
                      schedulerDecision: "defer",
                      contextPercentage: contextUsageEarly.percentage,
                      justAwaitedPublication: compartmentPhase.justAwaitedPublication,
                      activeRunBlocksMaterialization: lateActiveRunBlocksMaterialization,
                      forceMaterializationPercentage,
                  }),
              )
            : protectionCacheBustingPass;
        const calibrationBustReason = protectionFoldWillBust
            ? "fold"
            : contextUsage.percentage >= forceMaterializationPercentage
              ? "force"
              : deps.pendingMaterializationSessions.has(sessionId)
                ? "flush"
                : consumingDeferredEarly || compartmentPhase.justAwaitedPublication
                  ? "refresh"
                  : schedulerDecision === "execute"
                    ? "execute"
                    : "unknown";
        sessionDecisionCalibration(db, sessionId, {
            bustPermitted: protectionCacheBustingPass,
            modelKey: calibrationModelKey,
            bustReason: calibrationBustReason,
            onAdopt: (message) => sessionLog(sessionId, message),
        });
        // A cache-busting pass can lack input-token usage for the selected model:
        // the first pass after a process restart resets the reading, a model
        // switch clears it, and a provider that reports no usage never sends
        // one. Emergency tool-output reclaim needs a reading, so size the pass
        // here. This is a pressure reading, not a fit check: the over-window
        // first-pass check, the overflow-recovery bump and the final refusal
        // check stay the fit guards.
        //
        // The request is counted with calibrated ratios (`pressureTokens`): an
        // unseeded model counts neutrally. The fit envelope (`tokens`) doubles
        // an unseeded model's count; read as pressure it put healthy sessions
        // in the force band after a restart.
        //
        // The provider's own last reading, saved in session_meta, is preferred
        // when it is for this model and limit, however long ago it was taken. The
        // one exception is a count at or past the 95% emergency line while the
        // saved reading is lower: the request grew after that reading was taken
        // (a long paste or tool output while the host was down), and waiting for
        // the provider would send a request that may not fit.
        let contextUsageFromEstimate = hostOverWindow;
        let contextUsageFromSavedReading = false;
        if (contextUsage.inputTokens <= 0 && sizeAsPricedPass) {
            // Overflow recovery sizes the request the provider just rejected, so
            // the saved reading (the last accepted request, which predates it) is
            // never used here, and the request is counted with the fit envelope
            // as before: recovery is a fit decision, and the emergency planner
            // must plan its reclaim against the whole rejected request.
            const overflowRecoveryPass = usagePercentageSynthetic || emergencyRecoveryArmed;
            const savedProviderReading =
                overflowRecoveryPass || usageResetAfterRefusal
                    ? null
                    : savedProviderReadingForPass({
                          persisted: persistedUsageBeforeResets,
                          currentModelKey:
                              currentModelKeyForBoundary ?? (hardModelKey || undefined),
                          contextLimit: resolvedContextLimit,
                          lastResponseTime: sessionMeta.lastResponseTime,
                      });
            // Count the request this pass will serve, not the array as it stands:
            // the postprocess phase below adds the history head and the covered
            // instruction rows, removes the reasoning earlier passes removed and
            // may clear old reasoning (see servedRequestForSizing). Should that
            // projection fail, the array as it stands is counted.
            const servesHead = servesHistoryPair;
            const prefixBoundModel = isPrefixBoundThinkingModel(
                modelForBudget?.providerID,
                modelForBudget?.modelID,
            );
            let sizingInput: PricedPassSizingInput | undefined;
            let planInput: PricedPassPlanInput | undefined;
            try {
                sizingInput = pricedPassSizingInputFor(messages, {
                    meta: sessionMeta,
                    hardSignals: m0HardSignals,
                    // A fold re-renders m[0] at this pass's render budgets, which a
                    // model switch changes.
                    headFolds: protectionFoldWillBust,
                    // Reasoning is cleared only for a resolved provider, never on
                    // a pass held for signed thinking, and never partially on a
                    // prefix-bound model.
                    reasoning:
                        !compactionOff &&
                        !activeThinkingPrefixHold &&
                        resolvedProviderID !== undefined &&
                        !prefixBoundModel
                            ? {
                                  keepTokens: resolveKeepReasoningTokens(
                                      deps.keepReasoningTokens,
                                      currentModelKeyForBoundary,
                                  ),
                                  clearedThroughTag: sessionMeta.clearedReasoningThroughTag,
                                  proseRatio: sessionDecisionCalibration(db, sessionId).proseRatio,
                                  protectedThinkingMessages: protectedThinkingMessagesForSizing({
                                      db,
                                      sessionId,
                                      messages,
                                      activeThinkingTurn,
                                      providerID: resolvedProviderID,
                                      modelID: modelForBudget?.modelID,
                                  }),
                              }
                            : undefined,
                });
                planInput = {
                    db,
                    sessionId,
                    compactionOff,
                    fullFeatureMode,
                    schedulerDecision,
                    forceMaterializationPercentage,
                    signedThinkingHold: activeThinkingPrefixHold,
                    signedThinkingHoldCapPercentage:
                        !compactionOff && signedThinkingHold?.held === true
                            ? signedThinkingHold.capPercentage
                            : undefined,
                    firstRender:
                        servesHead &&
                        !(sessionMeta.cachedM0Bytes != null && sessionMeta.cachedM1Bytes != null) &&
                        !hasCompleteCachedM0M1(db, sessionId),
                    folds: protectionFoldWillBust,
                    explicitFlush: hasExplicitRefreshRequest(
                        deps.pendingMaterializationSessions,
                        sessionId,
                    ),
                    materializationRequested:
                        deps.pendingMaterializationSessions.has(sessionId) ||
                        (canConsumeDeferredLate && deferredMaterializationSessions.has(sessionId)),
                    historyRebuilt:
                        historyRebuiltThisPass ||
                        pendingCompartmentInjection?.rebuiltFromDb === true ||
                        rebuiltHistoryFromInitialPrepare,
                    alreadyRanThisTurn: heuristicsAlreadyRanThisTurn(
                        deps.lastHeuristicsTurnId,
                        sessionId,
                        currentTurnId,
                    ),
                };
            } catch (error) {
                sizingInput = undefined;
                sessionLog(
                    sessionId,
                    `transform: priced-pass sizing counts the array without the parts the pass adds: ${getErrorMessage(error)}`,
                );
            }
            const countRequest = (plan: PricedPassPlan) => {
                let sizingMessages: MessageLike[] = messages;
                if (sizingInput) {
                    try {
                        sizingMessages = servedRequestForSizing(sizingInput, plan);
                    } catch (error) {
                        sessionLog(
                            sessionId,
                            `transform: priced-pass sizing counts the array without the parts the pass adds: ${getErrorMessage(error)}`,
                        );
                    }
                }
                try {
                    return estimateFinalWireInputTokens({
                        messages: sizingMessages,
                        systemPromptTokens: sessionMeta.systemPromptTokens,
                        providerID: modelForBudget?.providerID,
                        modelID: modelForBudget?.modelID,
                        agentName: notificationParams.agent,
                        sessionId,
                    });
                } catch (error) {
                    sessionLog(
                        sessionId,
                        `transform: wire-estimate pressure fallback unavailable: ${getErrorMessage(error)}`,
                    );
                    return undefined;
                }
            };
            const usageBeforeSizing = contextUsage;
            // The reading a count gives this pass, without applying it.
            const readingFrom = (
                pressureEstimate: ReturnType<typeof estimateFinalWireInputTokens> | undefined,
            ) => {
                // Read against the window a provider reading of the same request is
                // a share of (the scheduler's local reading uses it too), so the
                // count reads the percentage that reading would. The two 95%
                // emergency lines read the hard wall instead.
                const countPercentage =
                    pressureEstimate?.pressureTokens !== undefined &&
                    Number.isFinite(pressureEstimate.pressureTokens) &&
                    typeof localReadingWindow === "number" &&
                    localReadingWindow > 0
                        ? (pressureEstimate.pressureTokens / localReadingWindow) * 100
                        : 0;
                const grewPastSavedReading =
                    savedProviderReading !== null &&
                    countPercentage >= 95 &&
                    countPercentage > savedProviderReading.percentage;
                const unchanged = {
                    source: "none" as const,
                    usage: usageBeforeSizing,
                    fromEstimate: hostOverWindow,
                    countPercentage,
                    grewPastSavedReading,
                    pressureEstimate,
                    usedProviderInput: false,
                };
                if (savedProviderReading && !grewPastSavedReading) {
                    return {
                        ...unchanged,
                        source: "saved" as const,
                        // Never lower a reading this pass already raised (the
                        // overflow-recovery bump).
                        usage: {
                            inputTokens: savedProviderReading.inputTokens,
                            percentage: Math.max(
                                usageBeforeSizing.percentage,
                                savedProviderReading.percentage,
                            ),
                        },
                    };
                }
                if (!pressureEstimate) return unchanged;
                const usage = resolveUnknownUsageFromWireEstimate({
                    usage: usageBeforeSizing,
                    pricedPass: true,
                    wireEstimateTokens: overflowRecoveryPass
                        ? pressureEstimate.tokens
                        : pressureEstimate.pressureTokens,
                    wireEstimateTrusted: pressureEstimate.trusted,
                    providerProvenInputTokens: providerProvenInputForRecovery,
                    providerProvenLimitTokens: providerProvenLimitForRecovery,
                    windowTokens: localReadingWindow,
                });
                if (usage.inputTokens <= 0) return { ...unchanged, usage };
                const usedProviderInput =
                    !pressureEstimate.trusted &&
                    providerProvenLimitForRecovery !== undefined &&
                    providerProvenInputForRecovery !== undefined &&
                    usage.inputTokens >= providerProvenInputForRecovery;
                return {
                    ...unchanged,
                    source: "estimate" as const,
                    usage,
                    usedProviderInput,
                    // A reading raised only by the local count, with no provider
                    // measurement and no overflow latch behind it.
                    fromEstimate:
                        !overflowRecoveryPass &&
                        !usedProviderInput &&
                        !usagePercentageSynthetic &&
                        usage.percentage > usageBeforeSizing.percentage,
                };
            };
            // Whether the pass clears reasoning and starts serving covered rows
            // depends on its rides, and the force ride on the reading this sizing
            // gives. Plan the pass from the reading it has before sizing, count
            // the request that plan serves, and keep the count when the plan
            // holds at the reading the count gives. Otherwise plan again from that
            // reading. Should the second plan not hold either, count the widest
            // request (nothing of the pass's own clearing, every row it may add),
            // which reads at least as high as the request any plan serves.
            const planAt = (usage: {
                percentage: number;
                fromEstimate: boolean;
            }): PricedPassPlan | undefined => {
                if (!sizingInput || !planInput) return undefined;
                try {
                    return planPricedPass(planInput, usage);
                } catch (error) {
                    sessionLog(
                        sessionId,
                        `transform: priced-pass sizing counts the widest request: ${getErrorMessage(error)}`,
                    );
                    return undefined;
                }
            };
            let plan =
                planAt({
                    percentage: usageBeforeSizing.percentage,
                    fromEstimate: hostOverWindow,
                }) ?? WIDEST_PRICED_PASS_PLAN;
            let reading = readingFrom(countRequest(plan));
            for (let attempt = 0; sizingInput && plan !== WIDEST_PRICED_PASS_PLAN; attempt++) {
                const next = planAt({
                    percentage: reading.usage.percentage,
                    fromEstimate: reading.fromEstimate,
                });
                if (next && sameSizingPlan(sizingInput, next, plan)) break;
                plan = next && attempt === 0 ? next : WIDEST_PRICED_PASS_PLAN;
                reading = readingFrom(countRequest(plan));
            }
            const sizedPlan = `sizedPlan=${plan.clearsReasoning ? "clears_reasoning" : "keeps_reasoning"}${plan.editsWholePrefix ? "+covered_rows" : ""}`;
            contextUsage = reading.usage;
            if (reading.source === "saved") {
                contextUsageFromSavedReading = true;
                sessionLog(
                    sessionId,
                    `transform: unknown provider usage; using saved provider reading for priced pass inputTokens=${contextUsage.inputTokens} percentage=${contextUsage.percentage.toFixed(1)} countPercentage=${reading.countPercentage.toFixed(1)} ${sizedPlan}`,
                );
            } else if (reading.source === "estimate" && reading.pressureEstimate) {
                const pressureEstimate = reading.pressureEstimate;
                contextUsageFromEstimate = reading.fromEstimate;
                sessionLog(
                    sessionId,
                    `transform: unknown provider usage; using ${reading.usedProviderInput ? "provider-proven input" : "wire estimate"} for priced pass inputTokens=${contextUsage.inputTokens} percentage=${contextUsage.percentage.toFixed(1)} trusted=${pressureEstimate.trusted} wireTokens=${pressureEstimate.tokens} pressureTokens=${pressureEstimate.pressureTokens}${reading.grewPastSavedReading ? ` grewPastSavedReading=${savedProviderReading?.percentage.toFixed(1)}` : ""} ${sizedPlan}`,
                );
            }
        }
        // A priced pass with no provider reading is sized just above, after the
        // hold was decided from the reading it had before (none). The hold is
        // then judged again on the sized reading, as it would have been had that
        // reading been known: it ends at or above its cap, and in force-band
        // pressure (the postprocess phase reads that same predicate from the
        // same reading when it lifts the hold's gate, so the two cannot
        // disagree). The history head stays frozen for this pass, since its
        // refresh and fold were already decided with the hold on, and the pass
        // was sized without them. Compaction off keeps its blanket hold.
        const sizedHoldEnd =
            activeThinkingPrefixHold && !compactionOff && signedThinkingHold?.held === true
                ? readingEndsHold({
                      usagePercentage: contextUsage.percentage,
                      capPercentage: signedThinkingHold.capPercentage,
                      refusedInputTokens,
                      forceBandPressure: forceBandConfirmed({
                          percentage: contextUsage.percentage,
                          fromEstimate: contextUsageFromEstimate,
                          forceMaterializationPercentage,
                          compactionOff,
                      }),
                  })
                : null;
        if (sizedHoldEnd !== null && signedThinkingHold) {
            activeThinkingPrefixHold = false;
            sessionLog(
                sessionId,
                `signed thinking hold: held=false reason=${sizedHoldEnd} heavyStepsBack=${signedThinkingHold.heavyStepsBack ?? "none"} heavyStepTokens=${signedThinkingHold.heavyStepTokens} usage=${contextUsage.percentage.toFixed(1)}% cap=${signedThinkingHold.capPercentage}% (sized reading${contextUsageFromEstimate ? ", local count" : ""})`,
            );
        }
        const protectionUsableSoft = windowGeometry?.usableSoft ?? boundaryContextLimit;
        const protectionFloor = resolveEpochFloorForPass(db, sessionId, {
            configuredOverride: deps.protectedTokens,
            tierOverrides: deps.protectedTokenTierOverrides,
            usableSoft: protectionUsableSoft,
            isCacheBustingPass: protectionCacheBustingPass,
            onRejectedProjectOverride: (warning) => sessionLog(sessionId, warning),
        });
        if (protectionFloor.snapshotChanged) {
            sessionLog(
                sessionId,
                `protected token floor snapshot: floor=${protectionFloor.floor} provenance=${protectionFloor.provenance === "override" ? "absolute" : protectionFloor.provenance} usableSoft=${protectionUsableSoft}`,
            );
        } else if (protectionFloor.preSnapshotInputChanged) {
            sessionLog(
                sessionId,
                `protected token floor remains frozen until next priced pass: floor=${protectionFloor.floor} reason=${protectionFloor.preSnapshotBustReason}`,
            );
        }
        const protectionWindow = getProtectionWindowForSession(
            db,
            sessionId,
            protectionFloor.floor,
        );
        const protectedTagNumbers = protectionWindow.protectedTagNumbers;
        // Pending operation IDs use tag-number coordinates despite the older "ID" name.
        const protectedTagIds = protectedTagNumbers;
        const protectedCutoff = protectionWindow.cutoff;

        // Whether the provider's own last reading puts this session at the
        // window. Read from the saved reading and its model, not from
        // `contextUsage`: recovery flags and local counts raise that number, and
        // it can hold the size another model's provider refused.
        const lastProviderReading = persistedUsageBeforeResets;
        const providerReadingAtWindow =
            lastProviderReading != null &&
            lastProviderReading.lastObservedModelKey !== null &&
            currentModelKeyForBoundary !== undefined &&
            piModelRefToCanonical(lastProviderReading.lastObservedModelKey) ===
                piModelRefToCanonical(currentModelKeyForBoundary) &&
            !usageResetAfterRefusal &&
            (!isFirstTransformPassForSession || contextUsageFromSavedReading) &&
            emergencyCeilingLimit > 0 &&
            (lastProviderReading.usage.inputTokens / emergencyCeilingLimit) * 100 >=
                BLOCK_UNTIL_DONE_PERCENTAGE;

        const tPostProcess = performance.now();
        dropProjectionEmergency = contextUsage.percentage >= 95;
        const postTransformResult = await runPostTransformPhase({
            opencode1: deps.storeGeneration === "v1",
            opencode2: deps.storeGeneration === "v2",
            structuralSentinelUpgradeFailed,
            releaseRecoveryPrefix: releaseRecoveryReplay,
            frozenRecoveryRequest: recovery.prefix
                ? () => {
                      try {
                          const frozen: unknown = JSON.parse(recovery.prefix?.json ?? "null");
                          return Array.isArray(frozen) ? frozen : null;
                      } catch {
                          return null;
                      }
                  }
                : undefined,
            restartedLastServedRequest:
                recovery.restartedSlotJson !== undefined
                    ? () => {
                          try {
                              const saved: unknown = JSON.parse(recovery.restartedSlotJson ?? "");
                              return Array.isArray(saved) ? saved : null;
                          } catch {
                              return null;
                          }
                      }
                    : undefined,
            normalizeRecoveryTail,
            compactionMarkerStrategy:
                deps.compactionMarkerStrategy ?? defaultCompactionMarkerStrategy,
            sessionId,
            db,
            messages,
            reclaimHostRows: deps.reclaimHostRows,
            // P0 perf: pass active-only tags. The downstream consumers
            // (applyHeuristicCleanup, nudger) both filter on
            // status === "active" and short-circuit otherwise — feeding
            // them active-only is identical behavior with much smaller
            // input. applyPendingOperations is the only consumer that
            // genuinely needs all statuses; it already handles a missing
            // preload by lazy-loading via getTagsBySession() internally,
            // and pending-op execution is the rare case (most passes have
            // 0 pending ops and skip applyPendingOperations entirely).
            tags: activeTags,
            targets,
            reasoningByMessage,
            messageTagNumbers,
            tagger: deps.tagger,
            ctxReduceAvailability,
            channel1StateBySession: deps.channel1StateBySession,
            todowriteAvailability,
            client: deps.client,
            activeAgent,
            batch,
            // A fit retry permits rebuilding signed thinking, not yielding the
            // protected tool tail. Only real pressure may open the 95% drop lane.
            contextUsage,
            contextUsageFromEstimate,
            usableWindow: resolvedContextLimit ?? 0,
            schedulerDecision,
            schedulerDeferReason,
            fullFeatureMode,
            temporalCandidates,
            temporalReplayIds,
            temporalObservedDecisions,
            compactionOff,
            canRunCompartments,
            awaitedCompartmentRun,
            phaseJustAwaitedPublication: compartmentPhase.justAwaitedPublication,
            compartmentInProgress,
            historyRefreshExplicitBeforePrepare,
            freezeM0M1,
            activeThinkingPrefixHold,
            directoryPrefixHold: unresolvedDirectoryHold,
            forceSignedRebuildForFit: thinkingFitRetries.has(sessionId) || !!recovery.rebuildReason,
            compactionModeTransition: compactionModeTransitionPending.has(sessionId),
            requestToolsChange: requestToolsRelease?.change ?? null,
            modelChangedOntoPrefixBound: modelChangedSinceLastUsage,
            readLastServedMessages: () => {
                const slot = getInMemorySlot(sessionId) ?? loadPersistedLkgSlot(db, sessionId);
                try {
                    return slot ? JSON.parse(slot.jsonPrefix) : null;
                } catch {
                    return null;
                }
            },
            deferredHistoryWasPendingAtPassStart,
            compartmentInjectionRebuiltFromDb: pendingCompartmentInjection?.rebuiltFromDb === true,
            expectedAbsentCompartmentBoundary: restoredBoundaryDiagnostic?.expectedAbsence,
            rebuiltHistoryFromInitialPrepare,
            historyRebuiltThisPass,
            canConsumeDeferredLate,
            sessionMeta,
            currentTurnId,
            // Postprocess reads pendingMaterializationSessions to decide
            // whether `/ctx-flush`-style materialization is queued, and
            // drains it after heuristics actually run. NOT the history
            // set — postprocess doesn't refresh `<session-history>`.
            pendingMaterializationSessions: deps.pendingMaterializationSessions,
            deferredHistoryRefreshSessions,
            deferredMaterializationSessions,
            lastHeuristicsTurnId: deps.lastHeuristicsTurnId,
            keepReasoningTokens: resolveKeepReasoningTokens(
                deps.keepReasoningTokens,
                currentModelKeyForBoundary,
            ),
            protectedTagIds,
            onPendingDropEligibility: (eligible) =>
                pendingDropEligibility.record(sessionId, dropProjectionKey(), eligible),
            protectedTagNumbers,
            protectedCutoff,
            protectedCount: protectionWindow.status.protectedCount,
            emergencyCeilingTokens,
            ...(refusedInputTokens === undefined ? {} : { refusedInputTokens, newestRefusedTag }),
            emergencyWall: {
                usableWindowTokens: emergencyCeilingLimit,
                provenBy: providerReadingAtWindow ? "reading" : null,
                primary: fullFeatureMode,
            },
            projectEmergencyWire: output.projectEmergencyWire
                ? (canEditWholePrefix) =>
                      output.projectEmergencyWire?.(
                          () =>
                              servedRequestForSizing(
                                  pricedPassSizingInputFor(messages, {
                                      meta: sessionMeta,
                                      hardSignals: m0HardSignals,
                                      headFolds: canEditWholePrefix && protectionFoldWillBust,
                                      reasoning: undefined,
                                  }),
                                  { editsWholePrefix: canEditWholePrefix, clearsReasoning: false },
                              ),
                          canEditWholePrefix,
                          imageBudgetRecovery,
                      )
                : undefined,
            pendingCompartmentInjection,
            prefixTrimSourceOrder,
            coveredHostInstructions,
            hiddenMessagesAtCompactionSeam,
            trimmedMessagesAtCompactionBoundary,
            didMutateFromFlushedStatuses,
            watermark,
            forceMaterializationPercentage,
            hasRecentReduceCall,
            // Session-scoped (not launch) identity so note-nudge + auto-search
            // target the resumed session's real project. See sessionProjectIdentity.
            projectPath: sessionProjectIdentity,
            sessionDirectory,
            autoSearch: deps.autoSearch,
            // Only forward caveman config for primary sessions. Subagents should
            // never receive their own caveman compression because they have no
            // equivalent recovery path and their context is already curated by
            // the primary agent that spawned them.
            cavemanTextCompression: !reducedMode ? deps.cavemanTextCompression : undefined,
            smartDrops: deps.smartDrops === true,
            protectedTools: deps.protectedTools,
            // Pass the single resolved provider through to postprocess so every
            // empty-sentinel gate and whole-message placeholder choice agrees for
            // this transform pass, including cold DB-recovered passes.
            resolvedProviderID,
            activeThinkingTurn,
            protectedThinkingMessages: thinkingRecovery.restore
                ? restoredTurnMessages(messages, protectedThinkingMessages)
                : undefined,
            restoreThinkingMessageIds: thinkingRecovery.restore
                ? new Set(
                      [...restoredTurnMessages(messages, protectedThinkingMessages)].flatMap(
                          (message) =>
                              typeof message.info.id === "string" ? [message.info.id] : [],
                      ),
                  )
                : undefined,
            restoreLatestTurnOriginals,
            resolvedModelID: modelForBudget?.modelID,
            appliedBindingRecoveryTarget,
            thinkingBindingRecoveryEnabledForModel: isPrefixBoundThinkingModel(
                modelForBudget?.providerID,
                modelForBudget?.modelID,
            ),
            trailingBlankSourceDecisions,
            passOutcome,
            historyRefreshSessions: deps.historyRefreshSessions,
            m0M1: {
                projectDirectory: sessionDirectory,
                ...renderOptions,
                hardSignals: m0HardSignals,
            },
        });
        // The pass recorded any strip the mode switch required; later passes
        // replay it from the persisted ledger.
        compactionModeTransitionPending.delete(sessionId);
        // Likewise for a request-tools release: its strip is persisted, so the
        // new tool list becomes the one later passes compare with.
        requestToolsRelease?.commit();
        if (recovery.prefix && recoveryReleased && !recoveryNormalized) {
            if (!recoveryBeforePostprocess)
                throw new Error("Cannot release recovery without its pre-edit snapshot");
            const released = releaseRecoveryPrefix({
                frozen: JSON.parse(recovery.prefix.json),
                before: recoveryBeforePostprocess,
                after: messages,
            });
            messages.splice(0, messages.length, ...released);
        }
        if (recovery.prefix && !recoveryReleased) {
            const renderedById = new Map<string, MessageLike[]>();
            for (const message of messages) {
                // The key must be the identity that recoveryTailSources holds. A session
                // origin note has no host id, so its replay identity is the key.
                const identity = hostOriginNoteReplayID(message.info) ?? message.info.id;
                if (!identity) continue;
                const group = renderedById.get(identity) ?? [];
                group.push(message);
                renderedById.set(identity, group);
            }
            const suffix = recoveryTailSources.flatMap(({ identity, pristineSystem }) =>
                pristineSystem ? [pristineSystem] : (renderedById.get(identity) ?? []),
            );
            messages.splice(0, messages.length, ...JSON.parse(recovery.prefix.json), ...suffix);
        }
        const recoveryReleaseReason =
            recovery.rebuildReason ??
            (recoveryNormalized
                ? "recovery_tail_normalized"
                : recoveryReleased
                  ? "recovery_prefix_released"
                  : postTransformResult.restartHeadChanged
                    ? "lkg_restart_head_changed"
                    : undefined);
        if (recoveryReleaseReason) postTransformResult.bustedThisPass = true;
        passOutcome.markFinalized();

        // Compaction-off: the emergency/overflow machinery is fully disarmed
        // (derived force-band tiered drop, absolute 95% fail-closed block, overflow-recovery latch).
        // A persisted latch is cleared by the off-transition, never consumed
        // here; overflow propagates to native compaction instead of blocking.
        const finalWireTail = describeFinalWireTail(messages);
        const logIncompleteFinalWire = createFinalWireIncompleteLogger(sessionId);
        // Share the host's sizing snapshot when it replaces the head or
        // budgets images after the shared transform.
        let hostFitInput: FinalWireTokenEstimateInput | null | undefined;
        const finalFitInput = (): FinalWireTokenEstimateInput => {
            if (hostFitInput === undefined)
                hostFitInput =
                    output.inputForFinalFit?.(postTransformResult.prefixMutationPermitted) ?? null;
            return (
                hostFitInput ?? {
                    messages,
                    systemPromptTokens: sessionMeta.systemPromptTokens,
                    providerID: modelForBudget?.providerID,
                    modelID: modelForBudget?.modelID,
                    agentName: notificationParams.agent,
                    sessionId,
                }
            );
        };
        const finalFitCounts = (served: FinalWireTokenEstimate) => {
            const input = finalFitInput();
            return fitRequestCounts(
                served,
                input.systemPromptTokens,
                input.toolDefinitionTokens ??
                    getExactSessionToolDefinitionTokens(
                        modelForBudget?.providerID,
                        modelForBudget?.modelID,
                        sessionId,
                    ),
            );
        };
        // The durable refusal marker remembers, across restarts, that a held
        // signed turn could not be made to fit. It applies only to a held pass:
        // an unheld pass strips and drains like any model without prefix-bound
        // thinking, so it is estimated and refused exactly as such a model is.
        const signedFitPreviouslyRefused =
            !compactionOff &&
            activeThinkingPrefixHold &&
            getMergedReasoningStrippedIds(db, sessionId).has(SIGNED_FIT_REFUSED_MARKER);
        let finalWireEstimate: ReturnType<typeof estimateFinalWireInputTokens> | undefined;
        if (postTransformResult.bustedThisPass) {
            try {
                finalWireEstimate = finalWireUsage.estimate(
                    sessionId,
                    {
                        ...finalFitInput(),
                        systemPromptHash: sessionMeta.systemPromptHash,
                    },
                    boundaryContextLimit,
                );
            } catch {
                sessionLog(
                    sessionId,
                    "calibration: completeness=partial reason=unavailable-returned-array-count",
                );
            }
        }
        if (!compactionOff) {
            // Recovery estimates provider input even while reusing cached messages.
            // Cache-busting passes also retain raw counts for telemetry; samples never drive decisions.
            const emergencyUsagePercentage = usagePercentageSynthetic
                ? Math.max(95, contextUsage.percentage)
                : windowGeometry?.usableHard && contextUsage.inputTokens > 0
                  ? (contextUsage.inputTokens / windowGeometry.usableHard) * 100
                  : contextUsage.percentage;
            finalWireEstimate =
                finalWireEstimate ??
                (emergencyUsagePercentage >= 95 ||
                schedulerDecision === "execute" ||
                signedFitPreviouslyRefused
                    ? finalWireUsage.estimate(
                          sessionId,
                          {
                              ...finalFitInput(),
                              systemPromptHash: sessionMeta.systemPromptHash,
                          },
                          boundaryContextLimit,
                      )
                    : undefined);
            if (finalWireEstimate) {
                const sizedMessages = hostFitInput?.messages ?? messages;
                logIncompleteFinalWire(finalWireEstimate, sizedMessages);
                sessionLog(
                    sessionId,
                    `transform: final-wire telemetry estimate=${finalWireEstimate.tokens} trusted=${finalWireEstimate.trusted} conversation=${finalWireEstimate.messageTokens.conversation} tools=${finalWireEstimate.messageTokens.toolCall} system=${finalWireEstimate.systemTokens} toolDefinitions=${finalWireEstimate.toolDefinitionTokens ?? "unknown"} tail=${hostFitInput ? describeFinalWireTail(sizedMessages) : finalWireTail}`,
                );
            }
            // Count the request this pass serves, for the next pass's execute
            // decision while the provider still reports no usage. A pass with a
            // provider reading records no count and clears any saved one. A pass
            // in overflow or model-shrink recovery also counts it, to check it
            // against the model's 95% line before it is sent (see
            // evaluateEmergencyFailClosed).
            const recoveryAdmissionPass =
                emergencyRecoveryArmed &&
                emergencyRecoveryOrigin !== null &&
                emergencyUsagePercentage >= 95;
            let servedPressureTokens: number | undefined;
            if (providerReadingMissing || recoveryAdmissionPass) {
                servedPressureTokens = finalWireEstimate?.pressureTokens;
                if (servedPressureTokens === undefined) {
                    try {
                        servedPressureTokens = estimateFinalWireInputTokens(
                            finalFitInput(),
                        ).pressureTokens;
                    } catch (error) {
                        sessionLog(
                            sessionId,
                            `transform: local count of the served request unavailable: ${getErrorMessage(error)}`,
                        );
                    }
                }
            }
            // Older OpenCode 2 hosts count checkpoint framing separately.
            // The host sizing snapshot already includes it.
            // Two inputs come from the previous turn and are accepted as they
            // are. The system prompt size is the last one measured: OpenCode 1
            // builds the system prompt after this transform, so on a model
            // switch it is the previous model's prompt (and 0 on a session's
            // first pass). The tool definitions of a route not yet measured
            // borrow the previous route's size. Both differ between models of
            // one agent by the provider-specific prompt and tool variants,
            // which is small next to the history a recovery pass summarizes,
            // and the next pass counts with the new model's own sizes.
            const recoveryAdmissionTokens =
                recoveryAdmissionPass && servedPressureTokens !== undefined
                    ? servedPressureTokens + (hostFitInput ? 0 : recoveryHostAddedTokens)
                    : undefined;
            const refusedRequestReducedToFit =
                refusedInputTokens !== undefined &&
                postTransformResult.emergencyReclaimedTokens > 0 &&
                trustedFinalRequestFits(finalWireEstimate, boundaryContextLimit);
            if (compartmentPhase.deferredJoin && joinRetryInput) {
                // Send now only what the checks after a finished wait would send:
                // a recovery request also has to stay under its 95% line, because
                // the historian can still make it smaller.
                const recoveryWindow = windowGeometry?.usableHard ?? resolvedContextLimit;
                const recoveryFits =
                    !recoveryAdmissionPass ||
                    (recoveryAdmissionTokens !== undefined &&
                        recoveryWindow !== undefined &&
                        recoveryAdmissionTokens <= recoveryLineTokens(recoveryWindow));
                const sendNow =
                    refusedRequestReducedToFit &&
                    recoveryFits &&
                    postTransformResult.prefixTrimStatus !== "refused";
                const measured = `estimate=${finalWireEstimate?.tokens ?? "unavailable"} trusted=${finalWireEstimate?.trusted ?? false} contextLimit=${boundaryContextLimit} emergencyReclaimed=${postTransformResult.emergencyReclaimedTokens}`;
                if (!sendNow) {
                    sessionLog(
                        sessionId,
                        `transform: the emergency drop alone is not enough after the size refusal; waiting for the compartment agent (${measured})`,
                    );
                    messages.splice(0, messages.length, ...joinRetryInput);
                    // This run's request is never sent, so the host checkpoint it
                    // settled is pending again for the run that is.
                    revertHostCheckpointPass(sessionId, deps.pendingMaterializationSessions);
                    // What the provider refused is no longer what this pass starts
                    // from: the drops above are saved. Without a complete count of
                    // the result, take them off the refused size.
                    const unsent =
                        finalWireEstimate?.trusted === true
                            ? finalWireEstimate.pressureTokens
                            : undefined;
                    await transform({}, output, undefined, {
                        run: compartmentPhase.deferredJoin,
                        unsentInputTokens: Math.max(
                            1,
                            unsent ??
                                (refusedInputTokens ?? 0) -
                                    postTransformResult.emergencyReclaimedTokens,
                        ),
                        newestCountedTag: unsent === undefined ? newestRefusedTag : undefined,
                    });
                    return;
                }
                sessionLog(
                    sessionId,
                    `transform: sending without waiting for the compartment agent: the emergency drop made the refused request fit (${measured}); the agent keeps running in the background`,
                );
            }
            localWireReadings.record({
                sessionId,
                providerReadingMissing,
                modelKey: localReadingModelKey,
                usableWindow: localReadingWindow,
                pressureTokens: providerReadingMissing ? servedPressureTokens : undefined,
            });
            if (
                (finalWireEstimate?.refusalGrade ||
                    (finalWireEstimate?.refusalBasis === "byte-bound" &&
                        finalWireEstimate.refusalTokens !== undefined)) &&
                boundaryContextLimit > 0 &&
                (finalWireEstimate.refusalTokens ?? finalWireEstimate.tokens) > boundaryContextLimit
            ) {
                const signedFitRetryWanted =
                    !thinkingFitRetries.has(sessionId) &&
                    activeThinkingPrefixHold &&
                    hasActiveAnthropicThinkingTurn(
                        messages,
                        resolvedProviderID,
                        modelForBudget?.modelID,
                    );
                if (signedFitRetryWanted && originalForThinkingFit) {
                    thinkingFitRetries.add(sessionId);
                    requestPendingMaterialization(
                        deps.pendingMaterializationSessions,
                        sessionId,
                        "fit_retry",
                    );
                    messages.splice(0, messages.length, ...originalForThinkingFit);
                    // Not sent, as above: what this run settled is pending again.
                    revertHostCheckpointPass(sessionId, deps.pendingMaterializationSessions);
                    try {
                        await transform({}, output);
                    } finally {
                        thinkingFitRetries.delete(sessionId);
                    }
                    return;
                }
                // A held pass that needs the retry but has no copy of its input
                // (the copy failed) is refused like a retry that still did not
                // fit, never sent over the window.
                if (signedFitRetryWanted) {
                    sessionLog(
                        sessionId,
                        "signed thinking fit: the held request is over the window and no copy of the pass input exists to retry from; refusing it",
                    );
                }
                // Only a held turn refuses on an estimated overflow: it cannot
                // reclaim anything, so sending would loop on provider rejections.
                // An unheld pass has already stripped and drained like any other
                // model's bust; if it is still over, the ordinary overflow path
                // (provider error, learned limit, emergency reclaim) takes over.
                if (
                    signedFitRetryWanted ||
                    thinkingFitRetries.has(sessionId) ||
                    postTransformResult.thinkingReleasedForFit ||
                    signedFitPreviouslyRefused
                ) {
                    // The omission ledger outlives the recursive retry flag and host restarts.
                    // Remember refusal there without granting another prefix rewrite or tool drop.
                    if (
                        !signedFitPreviouslyRefused &&
                        !addMergedReasoningStrippedIds(db, sessionId, [SIGNED_FIT_REFUSED_MARKER])
                    )
                        throw contextRefusalError("Cannot persist the signed-fit refusal");
                    throw contextRefusalError(
                        "The request remains over the model window after stripping signed thinking and reclaiming context",
                    );
                }
            }
            const currentModelKeyForRecovery = deps.getModelKey?.(sessionId);
            // A recovery pass that is not sent leaves recovery armed, so the next
            // turn continues it; only a recovery pass whose request fits clears
            // it (below). Something this pass ran may have cleared it already (a
            // historian run that found nothing to summarize at low real
            // pressure), so a refusing pass arms it again with its own origin.
            const keepRecoveryArmed = (): void => {
                if (!emergencyRecoveryArmed || emergencyRecoveryOrigin === null) return;
                try {
                    if (getOverflowState(db, sessionId).needsEmergencyRecovery) return;
                    recordOverflowDetected(
                        db,
                        sessionId,
                        undefined,
                        currentModelKeyForRecovery,
                        emergencyRecoveryOrigin,
                    );
                } catch (error) {
                    throw new EmergencyFailClosedError("Emergency recovery re-arm failed", {
                        cause: error,
                    });
                }
                sessionLog(
                    sessionId,
                    `transform: recovery was cleared during a pass that is not sent; armed again (${emergencyRecoveryOrigin}) for the next turn`,
                );
            };
            // The prefix trim could not place the history boundary, so the whole
            // window is about to go out uncut. That is harmless while it fits and
            // a guaranteed provider rejection when it does not. In the second
            // case the request is not sent, and the locally measured overflow
            // takes the road a provider rejection takes: overflow recovery is
            // armed, so the next pass summarizes older history and drops old tool
            // output before sizing the request again, and a newly published
            // summary moves the boundary. A recovery pass that still cannot cut
            // or fit keeps recovery armed while it is making room; one that
            // changed nothing records that state, and the refusal on it is final
            // until the conversation changes (see history-boundary-recovery.ts).
            // Only a trusted estimate arms recovery: an uncalibrated one proves
            // too little to spend a summarizer call on.
            if (postTransformResult.prefixTrimStatus === "refused") {
                const untrimmed =
                    finalWireEstimate ?? estimateFinalWireInputTokens(finalFitInput());
                if (untrimmed.tokens > boundaryContextLimit) {
                    const stateKey = historyBoundaryRecoveryStateKey(db, sessionId, passInputKey);
                    let remedy: HistoryBoundaryRefusalRemedy = "flush";
                    let recovery: string;
                    if (emergencyRecoveryArmed && emergencyRecoveryOrigin !== null) {
                        // Recovery ran on this pass. Whether it made room is read
                        // from what changed, not from the token estimate: the
                        // estimate can differ between passes over the same
                        // conversation, so a lower figure is no proof of room.
                        const madeRoom =
                            compartmentPhase.published ||
                            postTransformResult.droppedCount > 0 ||
                            postTransformResult.emergencyReclaimedTokens > 0 ||
                            (stateKey !== null &&
                                recoveryStateKeyAtPassStart !== null &&
                                stateKey !== recoveryStateKeyAtPassStart);
                        if (madeRoom) {
                            keepRecoveryArmed();
                            remedy = "send-again";
                            recovery = `${emergencyRecoveryOrigin} recovery made room this pass but not enough; it stays armed for the next turn`;
                        } else {
                            if (stateKey !== null)
                                markHistoryBoundaryRecoveryExhausted(sessionId, stateKey);
                            recovery = `${emergencyRecoveryOrigin} recovery ran this pass and made no room; it stays idle on this state`;
                        }
                    } else if (!untrimmed.trusted) {
                        recovery = "the estimate is not calibrated, so recovery is not armed";
                    } else if (isHistoryBoundaryRecoveryExhausted(sessionId, stateKey)) {
                        recovery = "recovery already ran on this exact state and made no room";
                    } else {
                        try {
                            recordOverflowDetected(
                                db,
                                sessionId,
                                undefined,
                                currentModelKeyForRecovery,
                                "history_boundary_over_window",
                            );
                            remedy = "send-again";
                            recovery =
                                "overflow recovery armed (history_boundary_over_window) for the next pass";
                        } catch (error) {
                            recovery = `arming overflow recovery failed: ${getErrorMessage(error)}`;
                        }
                    }
                    sessionLog(
                        sessionId,
                        `history boundary unresolved: prefix trim refused (${postTransformResult.prefixTrimRefusal ?? "no reason recorded"}) and the untrimmed request estimate ${untrimmed.tokens} (trusted=${untrimmed.trusted}) exceeds the context limit ${boundaryContextLimit}; not sending it; ${recovery}`,
                    );
                    throw new UnresolvedHistoryBoundaryError(
                        untrimmed.tokens,
                        boundaryContextLimit,
                        historyBoundaryRefusalCause(
                            postTransformResult.prefixTrimRefusal,
                            storedHistoryBoundaryPresence(db, sessionId),
                        ),
                        remedy,
                    );
                }
            }
            if (warmAppendFit) {
                const served = estimateFinalWireInputTokens(finalFitInput());
                const { localTokens, provenTokens } = finalFitCounts(served);
                if (
                    provenTokens !== undefined
                        ? provenTokens > warmAppendFit.limit
                        : isClearlyOverWindow(localTokens, warmAppendFit.limit)
                ) {
                    // The replayed request does not fit. Re-enter the fit path
                    // with the original host input so normal reclaim runs before
                    // its final admission check.
                    messages.splice(0, messages.length, ...warmAppendFit.input);
                    await transform({}, output, {
                        tokens: provenTokens ?? localTokens,
                        limit: warmAppendFit.limit,
                    });
                    return;
                }
            }
            // The pass began clearly over the window with nothing to replace the
            // history (see the check before the scheduler decision). Whatever
            // this pass reclaimed, a request still over the window does not go
            // out: the wrapper replays the last good request or refuses.
            if (unmanagedOverWindowPass) {
                const served = estimateFinalWireInputTokens(finalFitInput());
                const {
                    localTokens,
                    toolDefinitionTokens: localToolDefinitionTokens,
                    provenTokens: fitProvenTokens,
                } = finalFitCounts(served);
                const provenTokens = warmFitRetry ? fitProvenTokens : undefined;
                const servedTokens = provenTokens ?? localTokens;
                const toolDefinitionTokens =
                    provenTokens === undefined
                        ? localToolDefinitionTokens
                        : (served.toolDefinitionTokens ?? 0);
                if (
                    !Number.isFinite(servedTokens) ||
                    servedTokens > unmanagedOverWindowPass.limit
                ) {
                    sessionLog(
                        sessionId,
                        `over-window first pass not sent: the request is still about ${servedTokens} tokens after this pass (tool definitions: ${toolDefinitionTokens}), over the ${unmanagedOverWindowPass.limit}-token window (history started at ${unmanagedOverWindowPass.tokens}) (MC-H06)`,
                    );
                    throw new UnmanagedOverWindowError(servedTokens, unmanagedOverWindowPass.limit);
                }
                unmanagedOverWindowSessions.delete(sessionId);
                sessionLog(
                    sessionId,
                    `over-window first pass reduced: the request is about ${servedTokens} tokens (tool definitions: ${toolDefinitionTokens}; history started at ${unmanagedOverWindowPass.tokens}), under the ${unmanagedOverWindowPass.limit}-token window`,
                );
            }
            const timedOutHistorianFailure = compartmentPhase.historianJoinTimedOut
                ? historianJoinFailClosedMessage({
                      timedOut: true,
                      budgetMs: compartmentPhase.historianJoinBudgetMs,
                      finalWireEstimate,
                      contextLimitTokens: boundaryContextLimit,
                      joinedRun: compartmentPhase.historianJoinedRun,
                      failures: readHistorianFailureStreak(db, sessionId),
                      usagePercentage: contextUsage.percentage,
                  })
                : null;
            if (timedOutHistorianFailure) {
                sessionLog(
                    sessionId,
                    `transform: historian join refusal: ${timedOutHistorianFailure}; finalEstimate=${finalWireEstimate?.tokens ?? "unavailable"} estimateTrusted=${finalWireEstimate?.trusted ?? false} contextLimit=${boundaryContextLimit} emergencyReclaimed=${postTransformResult.emergencyReclaimedTokens}`,
                );
                keepRecoveryArmed();
                throw new EmergencyFailClosedError(timedOutHistorianFailure);
            }
            if (compartmentPhase.historianJoinTimedOut) {
                sessionLog(
                    sessionId,
                    `transform: proceeding after bounded historian join; trusted final-wire ${finalWireEstimate?.tokens} fits context limit ${boundaryContextLimit} after emergency reclaim=${postTransformResult.emergencyReclaimedTokens}`,
                );
            }
            const overflowStateForFinalWire = getOverflowState(
                db,
                sessionId,
                currentModelKeyForRecovery,
            );
            // A catalog or user-configured limit is useful for budgeting, but it cannot
            // prove that this provider accepts the recovered wire shape. Only the limit
            // parsed from this model's own overflow response may disarm recovery.
            const providerProvenLimitTokens =
                typeof currentModelKeyForRecovery === "string" &&
                currentModelKeyForRecovery.length > 0 &&
                overflowStateForFinalWire.detectedContextLimit > 0 &&
                piModelRefToCanonical(
                    overflowStateForFinalWire.detectedContextLimitModelKey ?? "",
                ) === piModelRefToCanonical(currentModelKeyForRecovery)
                    ? overflowStateForFinalWire.detectedContextLimit
                    : undefined;
            // The window the emergency band is measured against. A recovery
            // request is held to its 95% line while the historian can still
            // summarize older history, and to the whole window once it cannot.
            const recoveryWindowTokens = windowGeometry?.usableHard ?? resolvedContextLimit;
            const recoveryHistoryRemains = compartmentPhase.recoveryHistoryRemains;
            const recoveryServedRequest: RecoveryServedRequest | undefined =
                recoveryAdmissionTokens !== undefined &&
                typeof recoveryWindowTokens === "number" &&
                recoveryWindowTokens > 0
                    ? {
                          tokens: recoveryAdmissionTokens,
                          lineTokens: recoveryAdmissionLimitTokens(
                              recoveryWindowTokens,
                              recoveryHistoryRemains,
                          ),
                          historyRemains: recoveryHistoryRemains,
                      }
                    : undefined;
            const emergencyFailClosed = evaluateEmergencyFailClosed({
                usagePercentage: emergencyUsagePercentage,
                emergencyRecoveryArmed,
                emergencyRecoveryOrigin,
                foldMaterializedThisPass: postTransformResult.historianFoldMaterializedThisPass,
                finalWireEstimate,
                providerProvenLimitTokens,
                contextLimitTokens: boundaryContextLimit,
                // Read the post-drain tags only when the wire estimate can prove a refusal.
                protectedToolTokens: () =>
                    protectedToolTokenCount(
                        getActiveTagsBySession(db, sessionId),
                        deps.protectedTools,
                        resolveDecisionCalibration(
                            modelForBudget?.providerID,
                            modelForBudget?.modelID,
                        ),
                    ),
                recoveryServedRequest,
                refusedRequestReducedToFit,
            });
            if (emergencyFailClosed.disarm) {
                clearEmergencyRecovery(db, sessionId);
                forgetHistoryBoundaryRecovery(sessionId);
                sessionLog(
                    sessionId,
                    `emergency disarm: trusted final-wire ${emergencyFailClosed.disarm.finalWireTokens} under limit ${emergencyFailClosed.disarm.provenLimitTokens}`,
                );
            } else if (
                recoveryAdmissionPass &&
                !emergencyFailClosed.shouldAbort &&
                recoveryServedRequest !== undefined
            ) {
                // The recovery check counted this request within its limit, so
                // it fits. This is the one place a recovery pass ends its
                // recovery; a historian run that publishes a summary does not.
                // A request nothing could count (no window known, or the count
                // failed) is still sent, and recovery is left to the existing
                // disarms.
                clearEmergencyRecovery(db, sessionId);
                forgetHistoryBoundaryRecovery(sessionId);
                sessionLog(
                    sessionId,
                    `transform: recovery request admitted: about ${recoveryServedRequest.tokens} tokens, within ${recoveryServedRequest.lineTokens} of ${recoveryWindowTokens}; ${emergencyRecoveryOrigin} recovery ends`,
                );
            }
            if (emergencyFailClosed.shouldAbort) {
                keepRecoveryArmed();
                if (emergencyFailClosed.refusalMessage) {
                    throw contextRefusalError(emergencyFailClosed.refusalMessage);
                }
                const recoveryOverLimit =
                    emergencyFailClosed.reason === "recovery-request-over-limit" &&
                    recoveryServedRequest !== undefined;
                if (recoveryOverLimit) {
                    sessionLog(
                        sessionId,
                        recoveryServedRequest.historyRemains
                            ? `transform: recovery request still over the window: about ${recoveryServedRequest.tokens} tokens against the 95% line ${recoveryServedRequest.lineTokens} of ${recoveryWindowTokens}; not sending it, recovery stays armed for the next turn`
                            : `transform: recovery request still over the window: about ${recoveryServedRequest.tokens} tokens against the whole window ${recoveryServedRequest.lineTokens}, with no older history left to summarize; not sending it`,
                    );
                }
                // The notice must finish before host refusal so recovery instructions survive interruption.
                try {
                    await host.hostRefusalNotice(
                        deps.client,
                        sessionId,
                        // Recovery stays armed for the next turn, so a recovery
                        // refusal never tells the person to run /ctx-flush or
                        // /clear, as the emergency notice does.
                        recoveryOverLimit
                            ? recoveryRefusalNotice(recoveryServedRequest.historyRemains)
                            : EMERGENCY_REFUSAL_NOTICE,
                        notificationParams,
                    );
                } catch (error) {
                    throw new EmergencyFailClosedError("Emergency recovery notification failed", {
                        cause: error,
                        noticeHandled: true,
                    });
                }
                try {
                    // OpenCode 2 supplies a refusal callback because it has no v1 client abort method.
                    await host.hostRefuse(deps.client, sessionId);
                    recordUsageRefusal(db, sessionId);
                } catch (error) {
                    sessionLog(
                        sessionId,
                        "transform: emergency fail-closed abort failed; refusing to return a sendable prompt:",
                        getErrorMessage(error),
                    );
                    throw new EmergencyFailClosedError("Emergency recovery abort failed", {
                        cause: error,
                        noticeHandled: true,
                    });
                }
                // The abort prevents a fresh provider usage sample. Release the
                // stale-sample latch so the retry can reclaim additional tools.
                try {
                    clearEmergencyDropSample(db, sessionId);
                } catch (error) {
                    throw new EmergencyFailClosedError("Emergency recovery cleanup failed", {
                        cause: error,
                        noticeHandled: true,
                    });
                }
                sessionLog(
                    sessionId,
                    `EMERGENCY: fail-closed (reason=${emergencyFailClosed.reason}, recoveryOrigin=${emergencyRecoveryOrigin ?? "unknown"}, finalEstimate=${finalWireEstimate?.tokens ?? "unavailable"}, estimateTrusted=${finalWireEstimate?.trusted ?? false}, syntheticUsage=${usagePercentageSynthetic})`,
                );
                return;
            }
            // Last-resort size guard. A pass that recorded a degradation able
            // to grow or change its request (PASS_DEGRADATION_EFFECTS) has not
            // shown that it matches what a healthy pass would send. If its
            // request is over the model's limit, stop: the wrapper replays the
            // last good request or refuses, instead of sending a request the
            // provider rejects. Any other pass is served exactly as a healthy
            // one, over the limit or not, and the emergency drop and
            // provider-overflow recovery handle it as before. That includes a
            // pass whose estimate is untrusted, i.e. missing a part it could
            // not count, such as a system prompt not yet measured on a
            // session's first pass: a missing measurement says nothing about
            // whether the pass is degraded. A missing part can only make the
            // estimate smaller, so on a degraded pass an untrusted estimate
            // already over the limit is over it for certain. A healthy pass
            // pays nothing here: it is only estimated when such a degradation
            // was recorded and no estimate exists yet.
            const requestChangingDegradations = passOutcome.degradations.filter((degradation) =>
                degradationChangesRequest(degradation.site),
            );
            if (requestChangingDegradations.length > 0) {
                try {
                    finalWireEstimate ??= estimateFinalWireInputTokens(finalFitInput());
                } catch (error) {
                    sessionLog(sessionId, "degraded pass size guard could not estimate:", error);
                }
                // The limit falls back to inputTokens / percentage, which is
                // 0 when a synthetic usage bump meets an empty input sample;
                // no limit proves nothing about fit.
                if (
                    finalWireEstimate &&
                    boundaryContextLimit > 0 &&
                    (!Number.isFinite(finalWireEstimate.tokens) ||
                        finalWireEstimate.tokens > boundaryContextLimit)
                ) {
                    sessionLog(
                        sessionId,
                        `degraded pass over the context limit: estimate=${finalWireEstimate.tokens} trusted=${finalWireEstimate.trusted} limit=${boundaryContextLimit} degradations=${requestChangingDegradations.map((item) => item.site).join(",")}; not sending it`,
                    );
                    throw new DegradedPassRefusalError("served-request-over-limit", {
                        estimatedTokens: finalWireEstimate.tokens,
                        contextLimitTokens: boundaryContextLimit,
                    });
                }
            }
        }
        logIncompleteFinalWire(finalWireEstimate, hostFitInput?.messages ?? messages);
        if (!finalWireEstimate) {
            sessionLog(
                sessionId,
                `transform: final-wire telemetry estimate=unavailable trusted=false conversation=unknown tools=unknown system=unknown toolDefinitions=unknown tail=${finalWireTail}`,
            );
        }

        // Keep the durable untagged-message record equal to what this pass serves
        // untagged, before the pass is served: a restart then keeps serving them
        // untagged. It empties once a pass tagged them (or none is left to serve).
        // The pass's instruction-row decisions (see
        // pendingHostInstructionDecisions) go into the same replay-document
        // update. This is the last refusal site before the capture: a failed
        // update saves neither, refuses the pass, and the last good request is
        // replayed. Rows are marked retired on the served messages only once the
        // update is saved.
        const instructionDecisions = postTransformResult.pendingHostInstructionDecisions;
        const reclaim = instructionDecisions?.reclaim;
        const decisionsDue =
            instructionDecisions !== undefined &&
            (instructionDecisions.retention || reclaim?.hasDecisions === true);
        if (!compactionOff) {
            const stillUntagged =
                untaggedReplayTailServed && !recoveryNormalized ? [...untaggedReplayIds] : [];
            const untaggedChanged =
                JSON.stringify([...new Set(stillUntagged)].sort()) !==
                JSON.stringify([...new Set(persistedUntaggedInputIds)].sort());
            if (
                (untaggedChanged || decisionsDue) &&
                !persistLkgUntaggedInputIds(
                    db,
                    sessionId,
                    untaggedChanged ? stillUntagged : undefined,
                    decisionsDue
                        ? (doc) =>
                              recordHostInstructionDecisions(doc, {
                                  retention: instructionDecisions?.retention === true,
                                  record: reclaim ? (target) => reclaim.record(target) : undefined,
                              })
                        : undefined,
                )
            ) {
                if (decisionsDue) {
                    const failure = new Error(
                        "Cannot persist the last-good records with this pass's instruction-row decisions",
                    );
                    sessionLog(
                        sessionId,
                        "transform refused degraded pass site=host-instruction-retention-persistence-failure:",
                        failure,
                    );
                    failPass("host-instruction-retention-persistence-failure", failure);
                }
                throw new Error("Cannot persist the last-good untagged-message record");
            }
        }
        if (imageBudgetRecovery && !fullFeatureMode) clearEmergencyRecovery(db, sessionId);
        reclaim?.markRetired();
        reclaim?.settle?.();
        // The system date rides a bust, but on a prefix-bound model only one
        // that serves no signed thinking: every such block is bound to the
        // system prompt in front of it, whether the bust kept it (it edited
        // nothing in front of it) or a hold did. The served array, after every
        // strip and any recovered prefix, is what decides. The last argument
        // reports that fact to the system hook as well, which keeps the date
        // frozen on a permitted pass that still serves signed thinking.
        const signedThinkingServed =
            isPrefixBoundThinkingModel(modelForBudget?.providerID, modelForBudget?.modelID) &&
            servesThinkingBlock(messages, modelForBudget?.providerID, modelForBudget?.modelID);
        finishSystemDateRefresh(
            deps.historyRefreshSessions,
            dateRequest,
            (postTransformResult.bustedThisPass &&
                !activeThinkingPrefixHold &&
                !signedThinkingServed) ||
                postTransformResult.thinkingReleasedForFit === true,
            signedThinkingServed,
        );
        if (
            activeThinkingPrefixHold &&
            !postTransformResult.thinkingReleasedForFit &&
            sessionMeta.cachedM0Bytes != null &&
            sessionMeta.cachedM1Bytes != null
        ) {
            recordHeldHeadForRequest(
                sessionId,
                currentLkgRequestIdentity(sessionId),
                (ownsHistory) => deferDeliveredSystemRefresh(deps, sessionId, ownsHistory),
            );
        }
        // On a normal completed pass, save the prefix through the last stable
        // message in the existing background callback. Recovery must retain every
        // returned message, including its already-served raw tail. Models whose
        // thinking signatures depend on earlier bytes also need complete arrays
        // to reproduce those bytes after restart. OpenCode 2 saves every request
        // complete, because the rows of a running turn go out tagged and a replay
        // that took them from the host would send them without their tags.
        // OpenCode 1 has the same gap. It is left out only because nothing has
        // shown yet which rows its host changes in the middle of a turn.
        //
        // Once captureLkgSlot below has taken this pass's output, the request is
        // decided: nothing after it may turn the pass into a refusal, or the
        // wrapper would hold the refused output as the last good request. Every
        // statement after the capture runs through afterCapture, except
        // noteLkgHealthyPrefix, which the next pass needs to be correct.
        const captureLastGood = () => {
            if (passOutcome.captureEligible || recovery.prefix || recoveryReleaseReason) {
                const keys = resolveLkgModelKeys(messages);
                const modelKey = modelForBudget
                    ? `${modelForBudget.providerID}/${modelForBudget.modelID}`
                    : keys.modelKey;
                const providerKey = modelForBudget?.providerID ?? keys.providerKey;
                const captured = captureLkgSlot({
                    completeOutput:
                        !!recovery.prefix ||
                        !!recoveryReleaseReason ||
                        isPrefixBoundThinkingModel(resolvedProviderID, modelForBudget?.modelID) ||
                        (deps.storeGeneration === "v2" && "changeable"),
                    sessionId,
                    input: lkgInput,
                    output: messages,
                    modelKey,
                    providerKey,
                    systemPromptTokens: sessionMeta.systemPromptTokens,
                    agentName: notificationParams?.agent,
                });
                if (captured) {
                    // Preserve ordinary publication timing. Recovery already published
                    // dirty before returning, so its fence stays dirty until this save lands.
                    afterCapture(sessionId, "deferred last-good save", () => {
                        const capturedSlot = getInMemorySlot(sessionId);
                        const identity = getInMemorySlotIdentity(sessionId);
                        if (!capturedSlot || !identity) return;
                        const revision =
                            lkgDirtyRevision(sessionId) ??
                            dirtyLkgRecoveryRevision(sessionId, capturedSlot);
                        const fence = {
                            ownDirtyRevision: revision,
                            requiredRevision:
                                revision && ownsLkgDirtyFence(sessionId, revision)
                                    ? revision
                                    : undefined,
                            rebuild: !!recoveryReleaseReason,
                            retainDirtyRevision:
                                recovery.prefix && !recoveryReleaseReason ? revision : undefined,
                        };
                        const publication = { fence, handledByDispose: false };
                        const generation = holdLkgCaptureGeneration(sessionId);
                        lastGoodPublications?.set(identity, publication);
                        queuedLastGood?.set(sessionId, {
                            slot: capturedSlot,
                            publication,
                            isCurrent: generation.isCurrent,
                        });
                        const release = () => {
                            generation.release();
                            if (queuedLastGood?.get(sessionId)?.publication === publication)
                                queuedLastGood.delete(sessionId);
                        };
                        // Even a brief wait for SQLite must not delay the request.
                        try {
                            withoutSqliteTransformPass(() =>
                                setImmediate(function saveDeferredLastGood() {
                                    try {
                                        // Eviction does not invalidate a request, but a newer capture
                                        // or an explicit drop does, even after the slot leaves the cache.
                                        if (!generation.isCurrent() || publication.handledByDispose)
                                            return;
                                        if (fence.requiredRevision) {
                                            const latest = getInMemorySlot(sessionId);
                                            if (
                                                !latest ||
                                                latest.capturedAt !== capturedSlot.capturedAt ||
                                                latest.jsonPrefix !== capturedSlot.jsonPrefix ||
                                                latest.lastInputMessageId !==
                                                    capturedSlot.lastInputMessageId ||
                                                latest.modelKey !== capturedSlot.modelKey ||
                                                latest.providerKey !== capturedSlot.providerKey
                                            )
                                                return;
                                        }
                                        if (
                                            saveLkgSlotToDb(
                                                db,
                                                sessionId,
                                                capturedSlot,
                                                undefined,
                                                fence,
                                            )
                                        )
                                            lastGoodPublications?.delete(identity);
                                    } catch (error) {
                                        sessionLog(
                                            sessionId,
                                            "Last-good deferred publication remains uncertified:",
                                            error,
                                        );
                                    } finally {
                                        release();
                                    }
                                }),
                            );
                        } catch (error) {
                            release();
                            throw error;
                        }
                    });
                    noteLkgHealthyPrefix(sessionId, lkgInput, messages, !!recoveryReleaseReason);
                }
                if (!captured) {
                    if (postTransformResult.bustedThisPass)
                        dropSlot(sessionId, "lkg_refresh_declined");
                    noteUncertifiedNormalLkg(
                        sessionId,
                        invalidateCleanLkgRecoveryFence(
                            sessionId,
                            () => loadPersistedLkgSlot(db, sessionId, true),
                            lkgDirtyRevision(sessionId),
                        ),
                    );
                }
            } else if (passOutcome.degradations.length > 0) {
                if (compactionOff) {
                    noteUncertifiedNormalLkg(
                        sessionId,
                        invalidateCleanLkgRecoveryFence(
                            sessionId,
                            () => loadPersistedLkgSlot(db, sessionId, true),
                            lkgDirtyRevision(sessionId),
                        ),
                    );
                }
                sessionLog(
                    sessionId,
                    `lkg_capture_declined degradations=${passOutcome.degradations.map((item) => item.site).join(",")}`,
                );
            }
        };
        const commitHostShapeRepair = postTransformResult.commitHostShapeRepair;
        // OpenCode 2 still has a final admission check outside the shared transform.
        // Neither the repair nor its last-good copy can stand for a refused request.
        if (!commitHostShapeRepair) captureLastGood();

        // The request is decided and goes out carrying the saved-change counter
        // its pass read at entry or raised before its first save. Record that, so
        // the next pass does not rebuild for a change this request serves. A
        // failure here leaves the debt, which costs the next pass one rewrite.
        // A head this pass wrote raised the counter in the head's own write;
        // the request carries that head too.
        const headRaise = takeHeadWriteRaise(sessionId);
        // Unless another writer raised meanwhile: the postprocess phase then
        // already chose the value read at entry (see servedRewriteEpoch there).
        const servedRewriteEpoch =
            postTransformResult.servedRewriteEpoch === undefined
                ? undefined
                : passSawForeignRaise(sessionId)
                  ? postTransformResult.servedRewriteEpoch
                  : Math.max(postTransformResult.servedRewriteEpoch, headRaise ?? 0);
        if (servedRewriteEpoch !== undefined)
            afterCapture(sessionId, "served saved-change record", () =>
                recordServedRewriteEpoch(db, sessionId, servedRewriteEpoch),
            );

        // An idle-expired request makes the provider re-read the whole prefix
        // even when this pass changed no message bytes, so record the expiry on
        // its own assistant for the cache diagnostics. A pass that removed the
        // provider's latest turn's thinking after a rejection changed bytes from
        // that turn on, without a rebuild of its own, so it records that reason.
        afterCapture(sessionId, "transform decision record", () => {
            if (
                postTransformResult.bustedThisPass ||
                hardCacheExpired ||
                thinkingRecovery.removedThisPass
            ) {
                recordPendingTransformDecision(sessionId, {
                    tsMs: Date.now(),
                    decision: schedulerDecision,
                    materialized: postTransformResult.materialized,
                    materializeReason: normalizeMaterializeReason(
                        "opencode",
                        postTransformResult.materializeReason ??
                            (thinkingRecovery.removedThisPass
                                ? LATEST_TURN_THINKING_REMOVED_REASON
                                : hardCacheExpired
                                  ? "ttl_idle"
                                  : null),
                        postTransformResult.materialized,
                    ),
                    systemHashPrev: postTransformResult.systemHashPrev,
                    systemHashNew: postTransformResult.systemHashNew,
                    m0ToolSetHashPrev: postTransformResult.m0ToolSetHashPrev,
                    m0ToolSetHashNew: postTransformResult.m0ToolSetHashNew,
                    m0ModelKeyPrev: postTransformResult.m0ModelKeyPrev,
                    m0ModelKeyNew: postTransformResult.m0ModelKeyNew,
                    emergency: postTransformResult.emergency,
                    droppedTokens: postTransformResult.droppedTokens,
                    droppedCount: postTransformResult.droppedCount,
                    inputTokens: contextUsage.inputTokens,
                    bustedThisPass: true,
                    lkgFrozenReleaseReason: recoveryReleaseReason,
                });
            } else {
                // A pass that changed no message bytes stages no decision row. Keep its
                // decision in memory anyway: if the system prompt hook detects a changed
                // prompt on the same request, that request still rewrites the provider's
                // prompt cache and its row is built from this decision.
                noteOpenCodeUnbustedPass(sessionId, {
                    tsMs: Date.now(),
                    decision: schedulerDecision,
                    materialized: postTransformResult.materialized,
                    materializeReason: normalizeMaterializeReason(
                        "opencode",
                        postTransformResult.materializeReason,
                        postTransformResult.materialized,
                    ),
                    systemHashPrev: postTransformResult.systemHashPrev,
                    systemHashNew: postTransformResult.systemHashNew,
                    m0ToolSetHashPrev: postTransformResult.m0ToolSetHashPrev,
                    m0ToolSetHashNew: postTransformResult.m0ToolSetHashNew,
                    m0ModelKeyPrev: postTransformResult.m0ModelKeyPrev,
                    m0ModelKeyNew: postTransformResult.m0ModelKeyNew,
                    emergency: postTransformResult.emergency,
                    droppedTokens: postTransformResult.droppedTokens,
                    droppedCount: postTransformResult.droppedCount,
                    inputTokens: contextUsage.inputTokens,
                    bustedThisPass: false,
                });
            }
        });
        logTransformTiming(sessionId, "postTransformPhase", tPostProcess);

        // Estimate the total token size of the transformed messages array so
        // the sidebar / dashboard can attribute inputTokens between System
        // (from system.transform), Tool Definitions (inferred as the
        // remainder), and Conversation (actual messages minus injected
        // compartments/facts/memories).
        //
        // Counts every token-bearing field across all part types Anthropic
        // serializes: text, reasoning (signed thinking we still forward for
        // the latest assistant), tool inputs, tool outputs, tool_result
        // content. Previously only `text` parts were counted, which produced
        // ~10x underestimates on sessions with long tool traces and pushed
        // the delta into Tool Definitions. This value intentionally includes
        // the injected <session-history> block — the display layer subtracts
        // compartmentTokens/factTokens/memoryTokens to isolate real
        // user/assistant conversation.
        // Split message content into two honest buckets for the sidebar:
        //   conversationTokens = real user/assistant discussion
        //                        (text, reasoning, images) — the part users
        //                        actually wrote/read
        //   toolCallTokens     = tool call I/O inside messages
        //                        (tool, tool_use, tool_result, tool-invocation)
        //                        — actionable, can be compacted by ctx_reduce
        // Tool DEFINITIONS (schemas OpenCode sends in the separate `tools`
        // parameter) are not in messages — they surface as a residual at
        // display time (inputTokens − system − messagesBlock − toolCalls).
        //
        // Cached per message ID. Messages are append-only once streaming
        // completes, so the token contribution of a completed message is
        // stable across transform passes. Cleared on message.removed events
        // (see hook-handlers.ts). On the rare mid-transform mutation (e.g.
        // historian-driven drop), the cache will be ~slightly stale until
        // the next cache-busting pass; acceptable drift for a display
        // estimate.
        afterCapture(sessionId, "conversation token estimate", () => {
            const msgTokens = getMessageTokensCache(sessionId);
            // Durable second tier: the tag store holds per-message real-token counts
            // computed ONCE at tag-insert time and persisted, so a cold pass (empty
            // in-process cache after restart) reads them instead of re-tokenizing the
            // tail. Injected m[0]/m[1] blocks and synthetic-todowrite are never
            // tagged, so they fall through to the live walk below and stay counted in
            // conversation_tokens — preserving the display-layer subtraction contract
            // (the RPC handler subtracts compartments/memories/docs/profile from this
            // total to isolate real conversation). A message with any NULL-count tag
            // (legacy, mid-backfill) is absent here this pass and live-tokenizes,
            // converging to the stored path once the tagger backfills it.
            let storedByMessage = new Map<
                string,
                { conversation: number; toolCall: number; hasNull: boolean }
            >();
            const uncachedMessageIds = messages.flatMap((message) => {
                const messageId = (message.info as { id?: string }).id;
                return messageId !== undefined && !msgTokens.has(messageId) ? [messageId] : [];
            });
            if (uncachedMessageIds.length > 0) {
                try {
                    storedByMessage = omitIncompleteFileTokenTotals(
                        db,
                        sessionId,
                        messages.flatMap((message) =>
                            message.info.id ? [{ id: message.info.id, parts: message.parts }] : [],
                        ),
                        getActiveTagTokenTotalsByMessage(db, sessionId, uncachedMessageIds),
                    );
                } catch {
                    storedByMessage = new Map();
                }
            }
            let conversationTokens = 0;
            let toolCallTokens = 0;
            for (const message of messages) {
                const mid = (message.info as { id?: string }).id;
                if (mid) {
                    const cached = msgTokens.get(mid);
                    if (cached) {
                        conversationTokens += cached.conversation;
                        toolCallTokens += cached.toolCall;
                        continue;
                    }
                    const stored = storedByMessage.get(mid);
                    if (stored && !stored.hasNull) {
                        conversationTokens += stored.conversation;
                        toolCallTokens += stored.toolCall;
                        msgTokens.set(mid, {
                            conversation: stored.conversation,
                            toolCall: stored.toolCall,
                        });
                        continue;
                    }
                }
                const estimated = estimateMessageTokens(message);
                if (mid) msgTokens.set(mid, estimated);
                conversationTokens += estimated.conversation;
                toolCallTokens += estimated.toolCall;
            }
            try {
                updateSessionMeta(db, sessionId, { conversationTokens, toolCallTokens });
            } catch (error) {
                // Pure display/telemetry optimization — never fail transform on a
                // BUSY/transient error here. Next pass will refresh the value.
                const code = (error as { code?: string } | null)?.code;
                if (code !== "SQLITE_BUSY") {
                    sessionLog(sessionId, "conversation_tokens UPDATE failed:", error);
                }
            }
        });

        // The final-array walk runs inside runPostTransformPhase after its last
        // byte mutation. Report both channel verdicts from that same baseline;
        // only Channel 2 mutates its lease here because Channel 1 delivers at a
        // later tool-result boundary.
        const channelBaseline = deps.channel1StateBySession?.get(sessionId);
        if (ctxReduceCallable && !compactionOff && channelBaseline) {
            try {
                const channel1State = getChannel1NudgeState(db, sessionId);
                const channel1Decision = decideChannel1({
                    ...channelBaseline,
                    lastNudgeUndropped: getLastNudgeUndropped(db, sessionId),
                    lastNudgeLevel: channel1State.level,
                    lastFireOrdinal: channel1State.ordinal,
                    currentRealUserTurnCount: channelBaseline.realUserTurnCount,
                    hasRecentReduce: channelBaseline.reducedSinceRefresh,
                    agentDropsAppliedThisPass: channelBaseline.agentDropsAppliedThisPass,
                    postReduceGracePending: channel1State.postReduceGracePending,
                    postReduceGraceBaselineU: channel1State.postReduceGraceBaselineU,
                    postReduceGracePreLevel: channel1State.postReduceGracePreLevel,
                });
                logNudgeEvaluation(
                    sessionId,
                    "transform",
                    formatChannel1Evaluation(channel1Decision),
                );

                const channel2Evaluation = evaluateChannel2(channelBaseline);
                const leaseBefore = getChannel2NudgeState(db, sessionId);
                if (
                    channelBaseline.evaluable &&
                    !channelBaseline.generationInvalidated &&
                    !channelBaseline.reducedSinceRefresh
                ) {
                    if (channel2Evaluation.shouldTrigger) {
                        casChannel2NudgeState(db, sessionId, "", "pending");
                    } else {
                        casChannel2NudgeState(db, sessionId, "pending", "");
                    }
                }
                const leaseAfter = getChannel2NudgeState(db, sessionId);
                logNudgeEvaluation(
                    sessionId,
                    "transform",
                    formatChannel2Evaluation(channel2Evaluation, {
                        leaseBefore,
                        leaseAfter,
                        gateHoldReason: channelBaseline.reducedSinceRefresh
                            ? "recent-reduce-refresh"
                            : undefined,
                    }),
                );
            } catch (error) {
                sessionLog(sessionId, "nudge evaluation/CAS failed (ignored):", error);
            }
        }

        const elapsed = (performance.now() - startTime).toFixed(1);
        sessionLog(
            sessionId,
            `transform completed in ${elapsed}ms (${messages.length} messages, ${targets.size} targets, watermark: ${watermark})`,
        );

        afterCapture(sessionId, "auto-embed scheduling", () =>
            withoutSqliteTransformPass(() => deps.maybeAutoEmbedSession?.(sessionId)),
        );

        const bindingRecovery = postTransformResult.thinkingBindingRecovery;
        if (bindingRecovery) {
            // A target this pass cannot clear stays armed. Every later pass
            // retries the clear before it reads the column, and does not apply
            // the recovery again meanwhile; the strips are already saved.
            const cleared = afterCapture(sessionId, "thinking binding recovery clear", () =>
                clearThinkingBindingRecoveryIf(db, sessionId, bindingRecovery.flagTarget),
            );
            if (cleared === undefined)
                noteBindingRecoveryAwaitingClear(sessionId, bindingRecovery.flagTarget);
            sessionLog(
                sessionId,
                `thinking binding recovery: stripped bound reasoning from ${bindingRecovery.messageIds.length} assistant(s) [${bindingRecovery.messageIds.join(",")}]; flag=${cleared === undefined ? "kept" : cleared ? "cleared" : "rearmed"}`,
            );
        }
        if (passOutcome.captureEligible)
            afterCapture(sessionId, "final wire usage capture", () =>
                finalWireUsage.capture(sessionId, {
                    ...finalFitInput(),
                    systemPromptHash: sessionMeta.systemPromptHash,
                }),
            );
        afterCapture(sessionId, "pass permission report", () =>
            deps.onPassPermission?.(
                sessionId,
                postTransformResult.prefixMutationPermitted,
                commitHostShapeRepair &&
                    ((visibleIDs) => {
                        commitHostShapeRepair(visibleIDs);
                        afterCapture(
                            sessionId,
                            "last-good host instruction repair",
                            captureLastGood,
                        );
                    }),
            ),
        );
        // If the provider refuses this request too, is there anything left that
        // would make the next one smaller? Older history to summarize was looked
        // for after this pass's own summaries, so a pass that just used up the
        // last of it leaves none either. A drop that took only some of the tool
        // output may take more next time.
        const exhaustedOnRecovery =
            drainBudgetUsagePercentage !== undefined &&
            (compartmentPhase.recoveryChainExhausted ||
                (compartmentPhase.recoveryHistoryExhausted &&
                    !compartmentPhase.compartmentInProgress &&
                    (postTransformResult.emergencyReclaimedTokens <= 0 ||
                        postTransformResult.emergencyDroppedAllTools)));
        noteServedRecoveryForOverflowHint(
            sessionId,
            exhaustedOnRecovery ? "history-exhausted" : undefined,
        );
    };

    const timedTransform: typeof transform = (input, output) =>
        withTransformTimingSummary(async () => {
            const sessionId = findSessionId(output.messages as MessageLike[]);
            if (sessionId) forgetHostCheckpointPass(sessionId);
            try {
                await transform(input, output);
                if (sessionId) forgetHostCheckpointPass(sessionId);
            } catch (error) {
                // A refused pass served nothing: a host checkpoint request it
                // settled must stay pending for the retry.
                if (sessionId)
                    revertHostCheckpointPass(sessionId, deps.pendingMaterializationSessions);
                // These refusals propagate; the wrapper does not replay a previously prepared request.
                if (sessionId && !deps.compactionOff && error instanceof EmergencyFailClosedError)
                    recordUsageRefusal(deps.db, sessionId);
                throw error;
            } finally {
                abandonUnfinishedSystemDateMessages(deps.historyRefreshSessions, output);
            }
        });
    return Object.assign(timedTransform, {
        clearSessionLogState,
        disposeLastGood(): void {
            if (!lastGoodPublications || disposingLastGood) return;
            disposingLastGood = true;
            const captures: {
                sessionId: string;
                slot: LkgSlot;
                publication: LastGoodPublication;
            }[] = [];
            for (const sessionId of loadedSessions) {
                const queued = queuedLastGood?.get(sessionId);
                if (queued?.isCurrent()) {
                    captures.push({
                        sessionId,
                        slot: queued.slot,
                        publication: queued.publication,
                    });
                } else {
                    const identity = getInMemorySlotIdentity(sessionId);
                    const publication = identity && lastGoodPublications.get(identity);
                    if (!publication) continue;
                    const slot = getInMemorySlot(sessionId);
                    if (!slot) continue;
                    captures.push({ sessionId, slot, publication });
                }
            }
            // Retry a failed deferred save only if its capture is still cached. If
            // eviction and a failed save both occurred, the next start rebuilds once.
            withoutSqliteTransformPass(() => {
                for (const { sessionId, slot, publication } of captures) {
                    // A busy writer stops this drain; deferred saves for untried sessions stay queued.
                    publication.handledByDispose = true;
                    try {
                        saveLkgSlotToDb(deps.db, sessionId, slot, undefined, {
                            ...publication.fence,
                            onlyIfNewer: true,
                        });
                    } catch (error) {
                        sessionLog(sessionId, "Last-good dispose publication given up:", error);
                        // Do not pay the connection's busy wait again for every session.
                        if (isTransientSqliteError(error)) break;
                    }
                }
            });
        },
        invalidateRustWireState(sessionId: string): void {
            rustModeTransform?.invalidateWireState(sessionId);
        },
        async clearRustSession(sessionId: string): Promise<void> {
            clearSessionLogState(sessionId);
            await rustModeTransform?.clearSession(sessionId);
        },
        /** The host disposed this instance; release the Rust adapter's process-wide registrations. */
        disposeRust(): void {
            rustModeTransform?.dispose();
        },
        /** This instance's Rust adapter, for its own messages-transform wrapper; null in TypeScript mode. */
        getRustReplayParticipant() {
            return rustModeTransform?.replayParticipant ?? null;
        },
        getRustWireCacheHeapStats() {
            return (
                rustModeTransform?.getHeapStats() ?? {
                    snapshots: 0,
                    rawContentSnapshots: 0,
                    estimatedBytes: 0,
                    sessions: [],
                }
            );
        },
    });
}

export { resolveHistoryBudgetTokens } from "./render-options";

import { protectedToolTokenCount } from "../../features/magic-context/reclaim-protection";
import { resolveDecisionCalibration } from "./decision-calibration";
import { noteServedModel } from "./served-check";
import {
    abandonUnfinishedSystemDateMessages,
    beginSystemDateRequest,
    bindSystemDateRequest,
    finishSystemDateRefresh,
    registerSystemDateRefresh,
    systemDateRequestForOutput,
    systemDateRequestIdentity,
    systemDateTurnId,
} from "./system-date-refresh";
