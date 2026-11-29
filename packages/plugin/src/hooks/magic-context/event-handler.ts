import type { createCompactionHandler } from "../../features/magic-context/compaction";
import { clearHostTokenBreakdownMemo } from "../../features/magic-context/host-token-breakdown-state";
import {
    awaitSessionIdentityDecision,
    forgetSessionIdentityDecision,
} from "../../features/magic-context/memory/session-identity-decision";
import { scheduleClearAndReindex } from "../../features/magic-context/message-index-async";
import {
    detectLatestTurnThinkingMismatch,
    detectOverflow,
    detectThinkingBindingMismatch,
    isPrefixBoundThinkingModel,
    isProviderRateLimit,
} from "../../features/magic-context/overflow-detection";
import { observeSessionActivity } from "../../features/magic-context/session-activity";
import { resolveSessionCacheTtl } from "../../features/magic-context/session-cache-ttl";
import { recordSessionProjectIdentity } from "../../features/magic-context/session-project-storage";
import {
    clearDetectedContextLimit,
    clearHistorianFailureState,
    clearPendingCompactionMarkerStateIf,
    deleteIndexedMessage,
    deleteTagsByMessageId,
    getHistorianFailureState,
    getMaxTagNumberBySession,
    getOrCreateSessionMeta,
    getOverflowState,
    getPendingCompactionMarkerState,
    getPersistedNoteNudge,
    getPersistedReasoningWatermark,
    markSessionCleanupPending,
    recordDetectedContextLimit,
    recordOverflowDetected,
    removeAutoSearchHintDecisionByMessageId,
    removeNoteNudgeAnchorByMessageId,
    removeStrippedPlaceholderId,
    setPersistedReasoningWatermark,
    updateSessionMeta,
} from "../../features/magic-context/storage";
import {
    getChannel2NudgeState,
    getPersistedCompactionMarkerState,
} from "../../features/magic-context/storage-meta-persisted";
import { clearSession } from "../../features/magic-context/storage-meta-session";
import type { Tagger } from "../../features/magic-context/tagger";
import { deleteTemporalDecision } from "../../features/magic-context/temporal-decisions";
import {
    clearTransformDecisionSession,
    scheduleOpenCodeTransformDecisionWrite,
} from "../../features/magic-context/transform-decision-log";
import type { ContextUsage, SessionMeta } from "../../features/magic-context/types";
import { captureWindowReport } from "../../features/magic-context/window-report-ledger";
import { forgetUnpublishedAutoSearchNoHint } from "../../shared/auto-search-lifecycle";
import { BoundedSessionMap } from "../../shared/bounded-session-map";
import { log, sessionLog } from "../../shared/logger";
import {
    getSdkContextLimit,
    refreshModelLimitsAfterAuthOnce,
    refreshModelLimitsFromApi,
} from "../../shared/models-dev-cache";
import { recordPromptSessionError } from "../../shared/prompt-async-transport";
import {
    isSuccessfulProviderCompletion,
    providerResponseFailed,
} from "../../shared/provider-response-completion";
import { hasTrustedAbsoluteWall } from "../../shared/window-geometry";
import { maybeDeliverChannel2 } from "./channel2-delivery";
import { removeCompactionMarkerForSession } from "./compaction-marker-manager";
import { noteContextLimitResolution } from "./context-limit-resolution";
import { CONTEXT_USAGE_TTL_MS } from "./context-usage";
import {
    getMessageRemovedInfo,
    getMessageUpdatedAssistantInfo,
    getMessageUpdatedInfo,
    getSessionCreatedInfo,
    getSessionErrorInfo,
    getSessionProperties,
} from "./event-payloads";
import {
    resolveContextLimit,
    resolveContextWindowGeometry,
    resolveModelKey,
    resolveOpenCodeOverflowLimit,
    resolveSessionId,
} from "./event-resolvers";
import { armBindingRecoverySafely, armLatestThinkingRecovery } from "./latest-thinking-recovery";
import {
    clearLkgMeasuredRequest,
    lkgProviderInputTotal,
    noteLkgProviderResponse,
} from "./lkg-measured-request";
import { dropSlot } from "./lkg-slot";
import { clearNoteNudgeTriggerOnly } from "./note-nudger";
import {
    recordOpenCodeProvenInputFloor,
    resolveOpenCodeProvenInputFloor,
} from "./opencode-proven-floor";
import {
    holdOverflowResendHint,
    noteServedRecoveryForOverflowHint,
    PROVIDER_OVERFLOW_NOTICE,
} from "./provider-overflow-notice";
import { readRawSessionMessages } from "./read-session-chunk";
import {
    clearTrackedOpenCodeSession,
    findLastAssistantModelFromOpenCodeDb,
    latestTrackedOpenCodeAssistantId,
    observeOpenCodeTurnEvent,
} from "./read-session-db";
import { forgetRawSessionOrdinalWatermark } from "./read-session-raw";
import { invalidateTrueRawTokenCache } from "./read-session-true-raw-tokens";
import { type NotificationParams, sendStatusNotification } from "./send-session-notification";
import { isAnthropicFamilyRoute } from "./sentinel";
import { dropServedRecord } from "./served-check";
import { clearMessageTokensCache } from "./transform";
import { resetDegradedCacheCount } from "./transform-postprocess-phase";

// Session/model pairs whose current run of above-window readings was logged.
const usageAboveWallLogSeen = new Set<string>();

type CacheTtlConfig = string | Record<string, string>;

interface ContextUsageEntry {
    usage: ContextUsage;
    updatedAt: number;
    lastResponseTime?: number;
    hasUsageTokens?: boolean;
}

interface MessageRemovedCleanupResult {
    clearedNoteNudge: boolean;
}

export interface EventHandlerDeps {
    contextUsageMap: Map<string, ContextUsageEntry>;
    /** A bridge's host-resolved window takes precedence over the OpenCode catalog. */
    usageContextWindow?: (sessionId: string, modelKey: string | undefined) => number | undefined;
    compactionHandler: ReturnType<typeof createCompactionHandler>;
    /**
     * Compaction-off mode (issue #266), boot-resolved. Overflow recovery is
     * never armed in this mode (record the provider-reported limit only, so
     * raw-usage math stays accurate) and Channel-2 delivery stays silent;
     * the off-transition clears any persisted intent.
     */
    compactionOff?: boolean;
    /** The host-side recovery arm is TS-only until the module protocol carries this flag. */
    thinkingBindingRecoveryEnabled?: boolean;
    onSessionCacheInvalidated?: (sessionId: string) => void;
    onRustWireInvalidated?: (sessionId: string) => void;
    onSessionDeleted?: (sessionId: string) => Promise<void> | void;
    rustSessionCleanup?: boolean;
    allowHomeProject?: boolean;
    subcConnectionFile?: string;
    config: {
        clear_reasoning_age?: unknown;
        execute_threshold_percentage?: number | { default: number; [modelKey: string]: number };
        execute_threshold_tokens?: { default?: number; [modelKey: string]: number | undefined };
        cache_ttl: CacheTtlConfig;
        cacheTtlConfigured?: boolean;
        commit_cluster_trigger?: { enabled: boolean; min_clusters: number };
    };
    sampleCacheTtlConfig?: () => { cache_ttl: CacheTtlConfig; cacheTtlConfigured?: boolean };
    tagger: Tagger;
    // openDatabase() returns Database | null, but the hook only constructs these
    // deps after it has already null-checked and disabled MC on storage failure,
    // so by this point db is always a live handle.
    db: import("../../shared/sqlite").Database;
    getLiveModel?: (sessionId: string) => { providerID: string; modelID: string } | undefined;
    /** The in-process client OpenCode hands the plugin; Channel 2 delivers through it. */
    client?: unknown;
    /** Channel 1 per-session metric baseline; read for the Channel 2 ceiling-nudge wording. */
    channel1StateBySession?: Map<string, import("./ctx-reduce-nudge").Channel1State>;
    /** Hold Rust module directives until the terminal `message.updated` event, just like TypeScript nudge directives, so both use the same host-side delivery path. */
    channel2DirectiveTextBySession?: Map<string, string>;
    getNotificationParams?: (sessionId: string) => NotificationParams;
    /**
     * Process-scoped set of Magic Context's own hidden child sessions, keyed by
     * sessionId. Populated here at `session.created` when the child's title
     * starts with `magic-context-`; read by the transform + system-prompt hooks
     * to fully exempt these sessions from the MC pipeline.
     */
    internalChildSessions?: Set<string>;
}

/** Title prefix used by every Magic Context hidden child session. */
const INTERNAL_CHILD_TITLE_PREFIX = "magic-context-";

function formatTokens(value: number): string {
    return value.toLocaleString();
}

function evictExpiredUsageEntries(contextUsageMap: Map<string, ContextUsageEntry>): void {
    const now = Date.now();
    for (const [sessionId, entry] of contextUsageMap) {
        if (now - entry.updatedAt > CONTEXT_USAGE_TTL_MS) {
            contextUsageMap.delete(sessionId);
        }
    }
}

/**
 * Fire-and-forget Channel 2 ceiling-nudge delivery for an assistant step-boundary
 * event. Primary sessions keep their existing final-stop fallback; subagents are
 * delivered only while their run is still active. No-ops unless a `pending`
 * intent exists; reads the undropped-token count from the Channel 1 baseline for
 * the nudge wording.
 */
async function deliverChannel2IfPending(deps: EventHandlerDeps, sessionId: string): Promise<void> {
    try {
        // Channel 2 fires for primaries AND subagents. Delivery routes through the
        // in-process client (input.client), which on OpenCode >= 1.17.7 coalesces
        // the synthetic-user nudge into the in-flight runner; it no-ops unless a
        // `pending` intent exists, a client is wired, and a subagent run is still
        // active.
        const baseline = deps.channel1StateBySession?.get(sessionId);
        // Context reduction makes the last measured token counts stale. Wait for
        // a successful refresh rather than using the pre-reduction estimate to
        // consume a reminder delivery opportunity.
        if (baseline?.reducedSinceRefresh) return;
        const delivered = await maybeDeliverChannel2(sessionId, {
            db: deps.db,
            client: deps.client,
            directiveText: deps.channel2DirectiveTextBySession?.get(sessionId),
            baseline,
            oldestReclaimableToolTags: baseline?.oldestReclaimableToolTags,
        });
        if (delivered || getChannel2NudgeState(deps.db, sessionId) !== "pending") {
            deps.channel2DirectiveTextBySession?.delete(sessionId);
        }
    } catch (error) {
        sessionLog(sessionId, "channel2 delivery wrapper failed (ignored):", error);
    }
}

function cleanupRemovedMessageState(
    deps: EventHandlerDeps,
    sessionId: string,
    messageId: string,
): MessageRemovedCleanupResult {
    const result = deps.db
        .transaction(() => {
            const removedTagNumbers = deleteTagsByMessageId(deps.db, sessionId, messageId);
            deleteTemporalDecision(deps.db, sessionId, messageId);
            sessionLog(
                sessionId,
                `event message.removed: deleted ${removedTagNumbers.length} tag(s) for message ${messageId}`,
            );

            const strippedPlaceholderRemoved = removeStrippedPlaceholderId(
                deps.db,
                sessionId,
                messageId,
            );
            sessionLog(
                sessionId,
                strippedPlaceholderRemoved
                    ? `event message.removed: removed ${messageId} from stripped placeholder ids`
                    : `event message.removed: stripped placeholder ids unchanged for ${messageId}`,
            );

            const removedNoteNudgeAnchor = removeNoteNudgeAnchorByMessageId(
                deps.db,
                sessionId,
                messageId,
            );
            const removedAutoSearchDecision = removeAutoSearchHintDecisionByMessageId(
                deps.db,
                sessionId,
                messageId,
            );
            const persistedNoteNudge = getPersistedNoteNudge(deps.db, sessionId);
            const clearedNoteNudgeTrigger = persistedNoteNudge.triggerMessageId === messageId;
            if (clearedNoteNudgeTrigger) {
                clearNoteNudgeTriggerOnly(deps.db, sessionId);
            }
            const clearedNoteNudge = removedNoteNudgeAnchor || clearedNoteNudgeTrigger;
            sessionLog(
                sessionId,
                clearedNoteNudge
                    ? `event message.removed: pruned note nudge state for ${messageId}`
                    : `event message.removed: note nudge state unchanged for ${messageId}`,
            );
            sessionLog(
                sessionId,
                removedAutoSearchDecision
                    ? `event message.removed: pruned auto-search decision for ${messageId}`
                    : `event message.removed: auto-search decision unchanged for ${messageId}`,
            );

            const currentWatermark = getPersistedReasoningWatermark(deps.db, sessionId);
            const maxRemainingTag = getMaxTagNumberBySession(deps.db, sessionId);
            if (currentWatermark > maxRemainingTag) {
                setPersistedReasoningWatermark(deps.db, sessionId, maxRemainingTag);
                sessionLog(
                    sessionId,
                    `event message.removed: reset reasoning watermark ${currentWatermark}→${maxRemainingTag}`,
                );
            } else {
                sessionLog(
                    sessionId,
                    `event message.removed: reasoning watermark unchanged at ${currentWatermark} (max tag ${maxRemainingTag})`,
                );
            }

            const removedIndexedMessages = deleteIndexedMessage(deps.db, sessionId, messageId);
            sessionLog(
                sessionId,
                `event message.removed: deleted ${removedIndexedMessages} indexed message row(s) for ${messageId}`,
            );

            return {
                clearedNoteNudge,
            };
        })
        .immediate();
    forgetUnpublishedAutoSearchNoHint(sessionId, messageId);
    return result;
}

export function createEventHandler(deps: EventHandlerDeps) {
    // The newest assistant message whose usage reached the pressure state, per
    // session. OpenCode delivers events to plugins without waiting for the
    // previous handler, so the event for one step of a tool turn can reach
    // this handler after the event for the next step. OpenCode message ids
    // ascend, so an older id arriving late must not overwrite the newer step's
    // prompt size.
    const newestUsageMessageIdBySession = new Map<string, string>();
    const notifiedStepBySession = new BoundedSessionMap<string>(1000);
    async function notifyProviderOverflow(
        sessionId: string,
        stepId: string | undefined,
        error: unknown,
    ) {
        if (!stepId || deps.internalChildSessions?.has(sessionId) || isProviderRateLimit(error))
            return;
        // The host can report one failed assistant step on two event types.
        // Count by step so the next rejection can still show a hint before recovery finishes.
        const previous = notifiedStepBySession.get(sessionId);
        if (previous !== undefined && stepId <= previous) return;
        notifiedStepBySession.set(sessionId, stepId);
        if (holdOverflowResendHint(sessionId)) return;
        await sendStatusNotification(deps.client, sessionId, PROVIDER_OVERFLOW_NOTICE, {
            toastDurationMs: 15_000,
            toastTitle: "Magic Context",
            toastVariant: "error",
            liveOnly: true,
        });
    }
    return async (input: { event: { type: string; properties?: unknown } }): Promise<void> => {
        evictExpiredUsageEntries(deps.contextUsageMap);
        observeOpenCodeTurnEvent(input.event.type, input.event.properties);

        const properties = getSessionProperties(input.event.properties);

        if (input.event.type === "session.created") {
            const info = getSessionCreatedInfo(input.event.properties);
            if (!info) {
                return;
            }

            // Flag our own hidden children (historian/dreamer)
            // by their `magic-context-` title prefix so the
            // transform + system-prompt hooks can fully exempt them. In-memory
            // only — these sessions never span a restart.
            if (
                deps.internalChildSessions &&
                info.parentID.length > 0 &&
                typeof info.title === "string" &&
                info.title.startsWith(INTERNAL_CHILD_TITLE_PREFIX)
            ) {
                deps.internalChildSessions.add(info.id);
                sessionLog(
                    info.id,
                    `marked internal magic-context child (title="${info.title}") — exempt from transform + injection`,
                );
            }

            try {
                // The host's creation directory also covers children that never run a transform.
                if (info.directory) {
                    recordSessionProjectIdentity(
                        deps.db,
                        info.id,
                        (
                            await awaitSessionIdentityDecision(info.id, info.directory, {
                                db: deps.db,
                                allowHomeProject: deps.allowHomeProject,
                                connectionFile: deps.subcConnectionFile,
                            })
                        ).identity,
                    );
                }
                const modelKey = resolveModelKey(info.providerID, info.modelID);
                const ttlConfig = deps.sampleCacheTtlConfig?.() ?? deps.config;
                updateSessionMeta(deps.db, info.id, {
                    isSubagent: info.parentID.length > 0,
                    cacheTtl: resolveSessionCacheTtl(
                        deps.db,
                        info.id,
                        ttlConfig.cache_ttl,
                        modelKey,
                        ttlConfig.cacheTtlConfigured,
                    ).value,
                });
            } catch (error) {
                sessionLog(info.id, "event session.created persistence failed:", error);
            }
            return;
        }

        if (input.event.type === "session.error") {
            const errInfo = getSessionErrorInfo(input.event.properties);
            if (!errInfo) {
                return;
            }
            recordPromptSessionError(errInfo.sessionID, errInfo.error);
            try {
                if (detectLatestTurnThinkingMismatch(errInfo.error)) {
                    const model = findLastAssistantModelFromOpenCodeDb(errInfo.sessionID);
                    if (
                        !deps.compactionOff &&
                        isAnthropicFamilyRoute(model?.providerID, model?.modelID)
                    ) {
                        armLatestThinkingRecovery(deps.db, errInfo.sessionID, model?.modelID);
                        dropSlot(errInfo.sessionID, "latest-thinking-recovery-arm");
                        deps.onSessionCacheInvalidated?.(errInfo.sessionID);
                    }
                    return;
                }
                const bindingMismatch = detectThinkingBindingMismatch(errInfo.error);
                if (bindingMismatch.isBindingMismatch) {
                    const model = findLastAssistantModelFromOpenCodeDb(errInfo.sessionID);
                    if (
                        deps.thinkingBindingRecoveryEnabled !== false &&
                        !deps.compactionOff &&
                        isPrefixBoundThinkingModel(model?.providerID, model?.modelID)
                    ) {
                        armBindingRecoverySafely(deps.db, errInfo.sessionID);
                        sessionLog(
                            errInfo.sessionID,
                            `thinking binding recovery armed from session.error (provider paths: failing=${bindingMismatch.failingBlockPath ?? "?"} firstChanged=${bindingMismatch.firstChangedPath ?? "?"})`,
                        );
                        dropSlot(errInfo.sessionID, "thinking-binding-recovery-arm");
                        deps.onSessionCacheInvalidated?.(errInfo.sessionID);
                    }
                    return;
                }

                const detection = detectOverflow(errInfo.error);
                if (!detection.isOverflow) {
                    return;
                }
                captureWindowReport({
                    db: deps.db,
                    sessionID: errInfo.sessionID,
                    providerID: errInfo.providerID,
                    modelID: errInfo.modelID,
                    matchedPattern: detection.matchedPattern,
                    reportedLimit: detection.reportedLimit,
                    reportedLimitProvenance: detection.reportedLimitProvenance,
                    error: errInfo.error,
                });
                // Subagents cannot recover from overflow themselves — the
                // transform-side emergency path (`needs_emergency_recovery` →
                // 95% → historian) is gated by `fullFeatureMode` and skips
                // subagents anyway. Recording the flag would just leave
                // orphan state that nothing ever consumes, and if the session
                // were ever re-classified as a primary it would silently
                // trigger unwarranted emergency recovery. The overflow error
                // still propagates to OpenCode / the parent agent through the
                // normal event pipeline; that's the right recovery surface.
                const sessionMeta = getOrCreateSessionMeta(deps.db, errInfo.sessionID);
                // Legacy session.error may omit the model. getLiveModel can
                // identify the outgoing model even on its first turn.
                const liveModel =
                    detection.coldRequestCap && (!errInfo.providerID || !errInfo.modelID)
                        ? deps.getLiveModel?.(errInfo.sessionID)
                        : undefined;
                const liveModelMatches =
                    liveModel &&
                    (!errInfo.providerID || liveModel.providerID === errInfo.providerID) &&
                    (!errInfo.modelID || liveModel.modelID === errInfo.modelID);
                const providerID =
                    errInfo.providerID ?? (liveModelMatches ? liveModel.providerID : undefined);
                const modelID =
                    errInfo.modelID ?? (liveModelMatches ? liveModel.modelID : undefined);
                const overflowModelKey =
                    resolveModelKey(providerID, modelID) ??
                    sessionMeta.lastObservedModelKey ??
                    undefined;
                const reportedLimit = resolveOpenCodeOverflowLimit(detection, providerID, modelID, {
                    db: deps.db,
                    sessionID: errInfo.sessionID,
                });
                if (sessionMeta.isSubagent) {
                    // Subagents can't run historian, so we skip the recovery
                    // flag — but the reported limit is still useful data for
                    // pressure math (consumed by resolveContextLimit via
                    // getOverflowState). Record it without arming recovery.
                    if (reportedLimit) {
                        recordDetectedContextLimit(
                            deps.db,
                            errInfo.sessionID,
                            reportedLimit,
                            overflowModelKey,
                            detection.reportedLimitProvenance,
                        );
                    }
                    sessionLog(
                        errInfo.sessionID,
                        `overflow detected on subagent: reportedLimit=${detection.reportedLimit ?? "unknown"} provenance=${detection.reportedLimitProvenance ?? "n/a"} pattern=${detection.matchedPattern ?? "n/a"} — recorded limit only (subagents cannot run historian)`,
                    );
                    return;
                }
                const existing = getOverflowState(deps.db, errInfo.sessionID);
                if (deps.compactionOff) {
                    // Compaction-off: never arm MC emergency recovery — the
                    // latch machinery is gated off and the off-transition
                    // clears any persisted latch. The provider-reported limit
                    // is still useful for raw-usage math (the sidebar's only
                    // numeric source in this mode), so record it without
                    // arming, exactly like the subagent path above.
                    if (reportedLimit) {
                        recordDetectedContextLimit(
                            deps.db,
                            errInfo.sessionID,
                            reportedLimit,
                            overflowModelKey,
                            detection.reportedLimitProvenance,
                        );
                    }
                    sessionLog(
                        errInfo.sessionID,
                        `overflow detected in compaction-off mode: reportedLimit=${detection.reportedLimit ?? "unknown"} provenance=${detection.reportedLimitProvenance ?? "n/a"} pattern=${detection.matchedPattern ?? "n/a"} — recorded limit only (recovery disarmed; native compaction owns the window)`,
                    );
                    return;
                }
                dropSlot(errInfo.sessionID, "overflow-recovery-arm");
                recordOverflowDetected(
                    deps.db,
                    errInfo.sessionID,
                    reportedLimit,
                    overflowModelKey,
                    "provider_overflow",
                    detection.reportedLimitProvenance,
                    detection.reportedInputTokens,
                );
                if (detection.reportedInputTokens) {
                    const provenLimit = getOverflowState(
                        deps.db,
                        errInfo.sessionID,
                        overflowModelKey,
                    ).detectedContextLimit;
                    deps.contextUsageMap.set(errInfo.sessionID, {
                        usage: {
                            inputTokens: detection.reportedInputTokens,
                            percentage:
                                provenLimit > 0
                                    ? (detection.reportedInputTokens / provenLimit) * 100
                                    : 100,
                        },
                        hasUsageTokens: true,
                        updatedAt: Date.now(),
                    });
                }
                sessionLog(
                    errInfo.sessionID,
                    `overflow detected via session.error: reportedLimit=${detection.reportedLimit ?? "unknown"} provenance=${detection.reportedLimitProvenance ?? "n/a"} pattern=${detection.matchedPattern ?? "n/a"} (previousRecovery=${existing.needsEmergencyRecovery})`,
                );
                deps.onSessionCacheInvalidated?.(errInfo.sessionID);
                await notifyProviderOverflow(
                    errInfo.sessionID,
                    latestTrackedOpenCodeAssistantId(errInfo.sessionID),
                    errInfo.error,
                );
            } catch (error) {
                sessionLog(errInfo.sessionID, "event session.error handling failed:", error);
            }
            return;
        }

        if (input.event.type === "message.updated") {
            const message = getMessageUpdatedInfo(input.event.properties);
            if (message?.sessionID) {
                try {
                    const rawInfo = properties?.info;
                    const time =
                        rawInfo && typeof rawInfo === "object" && "time" in rawInfo
                            ? (rawInfo.time as { created?: unknown } | undefined)?.created
                            : undefined;
                    observeSessionActivity(
                        deps.db,
                        message.sessionID,
                        typeof time === "number" ? time : Date.now(),
                    );
                } catch (error) {
                    sessionLog(
                        message.sessionID,
                        "event message.updated activity persistence failed:",
                        error,
                    );
                }
            }
            const info = getMessageUpdatedAssistantInfo(input.event.properties);
            if (!info) {
                const genericInfo = getMessageUpdatedInfo(input.event.properties);
                if (genericInfo?.role === "user") return;
                const sessionId = properties ? resolveSessionId(properties) : null;
                if (sessionId) {
                    sessionLog(
                        sessionId,
                        "event message.updated: no assistant info extracted from event",
                    );
                } else {
                    log(
                        "[magic-context] event message.updated: no assistant info extracted from event",
                    );
                }
                return;
            }

            noteLkgProviderResponse({
                sessionId: info.sessionID,
                responseId: info.messageID,
                modelKey:
                    info.providerID && info.modelID
                        ? `${info.providerID}/${info.modelID}`
                        : undefined,
                inputTokens: lkgProviderInputTotal(info.tokens),
                completedAt: info.completedAt,
                finish: info.finish,
                error: info.error,
            });

            // Invalidate this message's cached token contribution. The message
            // content is finalized at this event — if a prior transform pass
            // happened to cache partial/streaming content (or the message is
            // being edited/retried), the next pass must recompute. We fall
            // back to session-wide clear when the event lacks a message id.
            if (info.messageID) {
                clearMessageTokensCache(info.sessionID, info.messageID);
                invalidateTrueRawTokenCache({
                    sessionId: info.sessionID,
                    messageId: info.messageID,
                    reason: "message.updated",
                });
            } else {
                clearMessageTokensCache(info.sessionID);
                invalidateTrueRawTokenCache({
                    sessionId: info.sessionID,
                    reason: "message.updated",
                });
            }

            let messageHadOverflowError = false;

            if (info.error !== undefined && info.error !== null) {
                if (
                    detectLatestTurnThinkingMismatch(info.error) &&
                    !deps.compactionOff &&
                    isAnthropicFamilyRoute(info.providerID, info.modelID)
                ) {
                    armLatestThinkingRecovery(deps.db, info.sessionID, info.modelID);
                    dropSlot(info.sessionID, "latest-thinking-recovery-arm");
                    deps.onSessionCacheInvalidated?.(info.sessionID);
                    return;
                }
                const bindingMismatch = detectThinkingBindingMismatch(info.error);
                if (
                    bindingMismatch.isBindingMismatch &&
                    deps.thinkingBindingRecoveryEnabled !== false &&
                    !deps.compactionOff &&
                    isPrefixBoundThinkingModel(info.providerID, info.modelID)
                ) {
                    try {
                        armBindingRecoverySafely(deps.db, info.sessionID);
                        sessionLog(
                            info.sessionID,
                            `thinking binding recovery armed from message.updated (provider paths: failing=${bindingMismatch.failingBlockPath ?? "?"} firstChanged=${bindingMismatch.firstChangedPath ?? "?"})`,
                        );
                        dropSlot(info.sessionID, "thinking-binding-recovery-arm");
                        deps.onSessionCacheInvalidated?.(info.sessionID);
                    } catch (error) {
                        sessionLog(
                            info.sessionID,
                            "event message.updated thinking binding recovery persistence failed:",
                            error,
                        );
                    }
                }
            }

            // Secondary overflow-detection path: OpenCode attaches overflow
            // errors to the assistant message itself in addition to emitting
            // session.error. Checking both ensures we catch the error no
            // matter which event arrives first or fails to arrive at all.
            // Same subagent skip as the session.error path — subagents have
            // no emergency recovery machinery that can consume this flag.
            if (info.error !== undefined && info.error !== null) {
                const detection = detectOverflow(info.error);
                if (detection.isOverflow) {
                    messageHadOverflowError = true;
                    try {
                        captureWindowReport({
                            db: deps.db,
                            sessionID: info.sessionID,
                            providerID: info.providerID,
                            modelID: info.modelID,
                            matchedPattern: detection.matchedPattern,
                            reportedLimit: detection.reportedLimit,
                            reportedLimitProvenance: detection.reportedLimitProvenance,
                            attemptedTokens:
                                (info.tokens?.input ?? 0) +
                                (info.tokens?.cache?.read ?? 0) +
                                (info.tokens?.cache?.write ?? 0),
                            error: info.error,
                        });
                        const overflowModelKey = resolveModelKey(info.providerID, info.modelID);
                        const reportedLimit = resolveOpenCodeOverflowLimit(
                            detection,
                            info.providerID,
                            info.modelID,
                            { db: deps.db, sessionID: info.sessionID },
                        );
                        const metaForOverflow = getOrCreateSessionMeta(deps.db, info.sessionID);
                        if (metaForOverflow.isSubagent) {
                            // Still record the detected limit (useful for
                            // pressure math), but don't arm recovery — see
                            // session.error path above.
                            if (reportedLimit) {
                                recordDetectedContextLimit(
                                    deps.db,
                                    info.sessionID,
                                    reportedLimit,
                                    overflowModelKey,
                                    detection.reportedLimitProvenance,
                                );
                            }
                            sessionLog(
                                info.sessionID,
                                `overflow detected on subagent via message.updated: reportedLimit=${detection.reportedLimit ?? "unknown"} provenance=${detection.reportedLimitProvenance ?? "n/a"} pattern=${detection.matchedPattern ?? "n/a"} — recorded limit only`,
                            );
                        } else if (deps.compactionOff) {
                            // Compaction-off: record the limit only, never arm
                            // recovery (mirrors the session.error path above).
                            if (reportedLimit) {
                                recordDetectedContextLimit(
                                    deps.db,
                                    info.sessionID,
                                    reportedLimit,
                                    overflowModelKey,
                                    detection.reportedLimitProvenance,
                                );
                            }
                            sessionLog(
                                info.sessionID,
                                `overflow detected in compaction-off mode via message.updated: reportedLimit=${detection.reportedLimit ?? "unknown"} provenance=${detection.reportedLimitProvenance ?? "n/a"} pattern=${detection.matchedPattern ?? "n/a"} — recorded limit only`,
                            );
                        } else {
                            dropSlot(info.sessionID, "overflow-recovery-arm");
                            recordOverflowDetected(
                                deps.db,
                                info.sessionID,
                                reportedLimit,
                                overflowModelKey,
                                "provider_overflow",
                                detection.reportedLimitProvenance,
                                detection.reportedInputTokens,
                            );
                            if (detection.reportedInputTokens) {
                                const provenLimit = getOverflowState(
                                    deps.db,
                                    info.sessionID,
                                    overflowModelKey,
                                ).detectedContextLimit;
                                deps.contextUsageMap.set(info.sessionID, {
                                    usage: {
                                        inputTokens: detection.reportedInputTokens,
                                        percentage:
                                            provenLimit > 0
                                                ? (detection.reportedInputTokens / provenLimit) *
                                                  100
                                                : 100,
                                    },
                                    hasUsageTokens: true,
                                    updatedAt: Date.now(),
                                });
                            }
                            sessionLog(
                                info.sessionID,
                                `overflow detected via message.updated: reportedLimit=${detection.reportedLimit ?? "unknown"} provenance=${detection.reportedLimitProvenance ?? "n/a"} pattern=${detection.matchedPattern ?? "n/a"}`,
                            );
                            deps.onSessionCacheInvalidated?.(info.sessionID);
                            await notifyProviderOverflow(
                                info.sessionID,
                                info.messageID,
                                info.error,
                            );
                        }
                    } catch (error) {
                        sessionLog(
                            info.sessionID,
                            "event message.updated overflow persistence failed:",
                            error,
                        );
                    }
                }
            }

            const now = Date.now();
            const usageTokens = [
                info.tokens?.input,
                info.tokens?.cache?.read,
                info.tokens?.cache?.write,
            ];
            const hasUsageTokens = usageTokens.some(
                (value) => typeof value === "number" && value > 0,
            );
            const successfulCompletion = isSuccessfulProviderCompletion({
                completedAt: info.completedAt,
                finish: info.finish,
                error: info.error,
            });
            const responseFailed = providerResponseFailed({
                finish: info.finish,
                error: info.error,
            });
            const responseTime =
                typeof info.completedAt === "number" &&
                Number.isFinite(info.completedAt) &&
                info.completedAt > 0
                    ? info.completedAt
                    : now;
            const terminalAssistantUpdate = info.messageID !== undefined && successfulCompletion;
            if (terminalAssistantUpdate && info.messageID) {
                scheduleOpenCodeTransformDecisionWrite({
                    db: deps.db,
                    sessionId: info.sessionID,
                    messageId: info.messageID,
                    inputTokens:
                        (info.tokens?.input ?? 0) +
                        (info.tokens?.cache?.read ?? 0) +
                        (info.tokens?.cache?.write ?? 0),
                });
            }

            sessionLog(
                info.sessionID,
                `event message.updated: provider=${info.providerID} model=${info.modelID} hasUsageTokens=${hasUsageTokens} tokens.input=${info.tokens?.input} cache.read=${info.tokens?.cache?.read} cache.write=${info.tokens?.cache?.write} message.id=${info.messageID} session.id=${info.sessionID}`,
            );

            const hasKnownUsage = hasUsageTokens || deps.contextUsageMap.has(info.sessionID);
            // Completion and pressure are independent. Some providers omit usage
            // entirely; their successful replies still refresh the idle clock.
            // A shell, error or abort cannot spend an expiry, even with time.completed.
            if (successfulCompletion && !hasUsageTokens) {
                try {
                    const meta = getOrCreateSessionMeta(deps.db, info.sessionID);
                    const completedAt = responseTime;
                    if (completedAt > meta.lastResponseTime) {
                        updateSessionMeta(deps.db, info.sessionID, {
                            lastResponseTime: completedAt,
                        });
                    }
                } catch (error) {
                    sessionLog(info.sessionID, "event completion clock persistence failed:", error);
                }
            }
            if (!hasKnownUsage) {
                sessionLog(
                    info.sessionID,
                    "event message.updated: skipping — no usage tokens and no known usage",
                );
                return;
            }

            try {
                const modelKey = resolveModelKey(info.providerID, info.modelID);
                const updates: Partial<SessionMeta> = {};
                // last_response_time is the idle clock for the provider cache:
                // the cache-expiry status, the system date refresh and OpenCode
                // 2's idle host checkpoint measure from it. Usage proves the provider served a request;
                // successful completion above also proves it when usage is absent. OpenCode
                // creates the assistant message for a new request with zero
                // tokens before it runs that request's transform, and a request
                // the provider refuses (a spent quota) ends with zero tokens.
                // Stamping on those made the first pass after a long idle look
                // like it followed a fresh response.
                if (hasUsageTokens && !responseFailed) {
                    updates.lastResponseTime = responseTime;
                }

                const ttlConfig = deps.sampleCacheTtlConfig?.() ?? deps.config;
                if (typeof ttlConfig.cache_ttl === "string") {
                    updates.cacheTtl = resolveSessionCacheTtl(
                        deps.db,
                        info.sessionID,
                        ttlConfig.cache_ttl,
                        modelKey,
                        ttlConfig.cacheTtlConfigured,
                    ).value;
                } else if (modelKey) {
                    updates.cacheTtl = resolveSessionCacheTtl(
                        deps.db,
                        info.sessionID,
                        ttlConfig.cache_ttl,
                        modelKey,
                        ttlConfig.cacheTtlConfigured,
                    ).value;
                }

                const totalInputTokens =
                    (info.tokens?.input ?? 0) +
                    (info.tokens?.cache?.read ?? 0) +
                    (info.tokens?.cache?.write ?? 0);
                const hostWindow = deps.usageContextWindow?.(info.sessionID, modelKey);
                const baseGeometry = hasUsageTokens
                    ? resolveContextWindowGeometry(info.providerID, info.modelID)
                    : undefined;
                const trustedAbsoluteWall =
                    hostWindow ??
                    (baseGeometry && hasTrustedAbsoluteWall(baseGeometry)
                        ? baseGeometry.derivation.absoluteWall
                        : undefined);
                // Provider usage is the prompt size of a request the provider
                // accepted, so it is real pressure at any size. The trusted
                // window is configured (overlay or provider metadata) and can be
                // smaller than what the model actually serves. A reading past it
                // is real overflow of the user's limit: it counts in full
                // against the configured usable limit (pressure above 100%
                // drives the emergency band) but is not recorded as proven
                // capacity, which would silently widen the configured window.
                const aboveTrustedWall =
                    trustedAbsoluteWall !== undefined && totalInputTokens > trustedAbsoluteWall;
                const aboveWallLogKey = `${info.sessionID}|${modelKey ?? "unknown"}`;
                if (hasUsageTokens && aboveTrustedWall) {
                    if (!usageAboveWallLogSeen.has(aboveWallLogKey)) {
                        usageAboveWallLogSeen.add(aboveWallLogKey);
                        sessionLog(
                            info.sessionID,
                            `provider usage ${totalInputTokens} exceeds configured window ${trustedAbsoluteWall}; counted as real pressure against the configured limit`,
                        );
                    }
                } else {
                    usageAboveWallLogSeen.delete(aboveWallLogKey);
                }
                // Set when this reading needs a model-limit refresh. It runs only
                // after the reading is recorded (see below).
                let refreshLimitsAfterRecording: (() => Promise<void>) | undefined;
                if (hasUsageTokens) {
                    const pressureInputTokens = totalInputTokens;
                    const requestSucceeded = !messageHadOverflowError && !responseFailed;
                    const successfulUsageProof = requestSucceeded && !aboveTrustedWall;
                    // A limit learned from an earlier overflow error is stale
                    // once the provider accepts a larger request, whatever the
                    // configured window says, so it is cleared.
                    if (requestSucceeded) {
                        const rawOverflow = getOverflowState(deps.db, info.sessionID);
                        const detectedLimitMatchesModel =
                            rawOverflow.detectedContextLimitModelKey === null ||
                            (modelKey !== undefined &&
                                rawOverflow.detectedContextLimitModelKey === modelKey);
                        if (
                            rawOverflow.detectedContextLimit > 0 &&
                            detectedLimitMatchesModel &&
                            pressureInputTokens > rawOverflow.detectedContextLimit
                        ) {
                            clearDetectedContextLimit(deps.db, info.sessionID);
                            sessionLog(
                                info.sessionID,
                                `detected limit ${rawOverflow.detectedContextLimit} invalidated by a successful ${pressureInputTokens}-token request; using catalog/default`,
                            );
                            deps.onSessionCacheInvalidated?.(info.sessionID);
                        }
                    }

                    const sessionMeta = getOrCreateSessionMeta(deps.db, info.sessionID);
                    // A delayed usage update may follow a newer usage-less reply.
                    // It must not move the independently tracked response clock back.
                    if (!responseFailed) {
                        updates.lastResponseTime = Math.max(
                            sessionMeta.lastResponseTime,
                            responseTime,
                        );
                    }
                    // A proven floor belongs to the model whose accepted request
                    // proved it, the same rule resolveContextLimit applies. Carrying
                    // another model's floor over would give this model a limit none
                    // of its own requests supports.
                    const observedSafeInputTokens = resolveOpenCodeProvenInputFloor(
                        deps.db,
                        info.sessionID,
                        modelKey,
                    );
                    const provenSafeInputTokens = successfulUsageProof
                        ? Math.max(observedSafeInputTokens, pressureInputTokens)
                        : observedSafeInputTokens;
                    const readCatalogLimit = () =>
                        info.providerID && info.modelID
                            ? getSdkContextLimit(info.providerID, info.modelID)
                            : undefined;
                    const resolvePressure = () => {
                        const resolvedLimit =
                            hostWindow ??
                            resolveContextLimit(info.providerID, info.modelID, {
                                db: deps.db,
                                sessionID: info.sessionID,
                            });
                        const contextLimit = successfulUsageProof
                            ? Math.max(resolvedLimit, provenSafeInputTokens)
                            : resolvedLimit;
                        return {
                            contextLimit,
                            catalogLimit: readCatalogLimit(),
                            percentage:
                                contextLimit > 0 ? (pressureInputTokens / contextLimit) * 100 : 0,
                        };
                    };

                    const newestMessageId = newestUsageMessageIdBySession.get(info.sessionID);
                    if (
                        info.messageID !== undefined &&
                        newestMessageId !== undefined &&
                        info.messageID < newestMessageId
                    ) {
                        sessionLog(
                            info.sessionID,
                            `event message.updated: usage ${pressureInputTokens} from ${info.messageID} arrived after newer message ${newestMessageId}; keeping the newer reading`,
                        );
                        // Nothing is written: the newer event already recorded
                        // its usage and a later response time.
                        return;
                    }
                    if (info.messageID !== undefined) {
                        newestUsageMessageIdBySession.set(info.sessionID, info.messageID);
                    }

                    const recordPressure = (pressure: ReturnType<typeof resolvePressure>) => {
                        noteContextLimitResolution(info.sessionID, {
                            modelKey: modelKey ?? null,
                            limit: pressure.contextLimit,
                            catalog: pressure.catalogLimit ?? null,
                            detected: getOverflowState(deps.db, info.sessionID, modelKey)
                                .detectedContextLimit,
                            provenFloor: successfulUsageProof
                                ? provenSafeInputTokens
                                : observedSafeInputTokens,
                        });
                        sessionLog(
                            info.sessionID,
                            `event message.updated: totalInputTokens=${pressureInputTokens} contextLimit=${pressure.contextLimit} percentage=${pressure.percentage.toFixed(1)}%`,
                        );
                        const entry = {
                            usage: {
                                percentage: pressure.percentage,
                                inputTokens: pressureInputTokens,
                                providerUsage: {
                                    model: modelKey ?? "unknown/unknown",
                                    input: info.tokens?.input ?? 0,
                                    cache_read: info.tokens?.cache?.read ?? 0,
                                    cache_write: info.tokens?.cache?.write ?? 0,
                                    output: info.tokens?.output ?? 0,
                                    completed_at: responseTime,
                                    finish_reason:
                                        info.finish ?? (responseFailed ? "error" : "unknown"),
                                },
                            },
                            updatedAt: now,
                            lastResponseTime: now,
                            hasUsageTokens: true,
                        };
                        deps.contextUsageMap.set(info.sessionID, entry);

                        const historianFailureState = getHistorianFailureState(
                            deps.db,
                            info.sessionID,
                        );
                        if (historianFailureState.failureCount > 0 && pressure.percentage < 90) {
                            clearHistorianFailureState(deps.db, info.sessionID);
                            sessionLog(
                                info.sessionID,
                                `event message.updated: cleared historian failure state at ${pressure.percentage.toFixed(1)}%`,
                            );
                        }
                        return entry;
                    };

                    // The reading is recorded before anything is awaited.
                    // OpenCode does not wait for this handler before it runs the
                    // next transform, so a reading recorded after a network
                    // round trip can miss the pass it describes. That pass is
                    // the one that must see an over-limit reading to force
                    // compaction.
                    const recorded = resolvePressure();
                    const recordedEntry = recordPressure(recorded);

                    updates.lastContextPercentage = recorded.percentage;
                    updates.lastInputTokens = pressureInputTokens;
                    updates.lastUsageContextLimit = recorded.contextLimit;
                    updates.lastObservedModelKey = modelKey ?? null;
                    // Stored together with the model key above, so a switch to a
                    // model with no proof of its own stores no floor for it.
                    updates.observedSafeInputTokens = successfulUsageProof
                        ? provenSafeInputTokens
                        : observedSafeInputTokens;

                    // The model-limit refresh runs after the reading is recorded.
                    // A limit it changes is applied by recording this reading
                    // again, and only while it is still the session's latest
                    // reading. A transform pass reads its usage and its model
                    // limits together, with nothing awaited in between, so every
                    // pass sees either the reading before the refresh or the one
                    // after it, never a mix of the two.
                    refreshLimitsAfterRecording = async () => {
                        // Auth is provably live now (a request returned usage), so
                        // re-warm the model-limit cache once per process to
                        // overwrite any stale pre-auth limit (e.g. gpt-5.5 cached
                        // at the raw 922k before the OAuth 272k downshift applied,
                        // #179). No-op after the first successful warm.
                        if (deps.client) {
                            await refreshModelLimitsAfterAuthOnce(
                                deps.client as Parameters<
                                    typeof refreshModelLimitsAfterAuthOnce
                                >[0],
                            );
                        }
                        let catalogLimit = readCatalogLimit();
                        const catalogBelowProof =
                            successfulUsageProof &&
                            catalogLimit !== undefined &&
                            catalogLimit < provenSafeInputTokens;
                        if (catalogBelowProof && deps.client) {
                            const oldLimit = catalogLimit;
                            await refreshModelLimitsFromApi(
                                deps.client as Parameters<typeof refreshModelLimitsFromApi>[0],
                            );
                            catalogLimit = readCatalogLimit();
                            if (
                                catalogLimit !== undefined &&
                                catalogLimit >= provenSafeInputTokens
                            ) {
                                sessionLog(
                                    info.sessionID,
                                    `models-dev-cache: regression recovered for ${info.providerID}/${info.modelID} via refresh (was=${oldLimit}, now=${catalogLimit})`,
                                );
                            }
                        }

                        const refreshedUpdates: Partial<SessionMeta> = {};
                        // A newer reading, or a transform that cleared this one,
                        // replaces the map entry; either way this reading is no
                        // longer the one to update.
                        if (
                            catalogLimit !== recorded.catalogLimit &&
                            deps.contextUsageMap.get(info.sessionID) === recordedEntry
                        ) {
                            const refreshed = resolvePressure();
                            recordPressure(refreshed);
                            refreshedUpdates.lastContextPercentage = refreshed.percentage;
                            refreshedUpdates.lastUsageContextLimit = refreshed.contextLimit;
                        }

                        if (
                            catalogBelowProof &&
                            catalogLimit !== undefined &&
                            catalogLimit < provenSafeInputTokens &&
                            !sessionMeta.cacheAlertSent
                        ) {
                            const delivery = await sendStatusNotification(
                                deps.client,
                                info.sessionID,
                                `⚠️ Magic Context: OpenCode's catalog reports a context limit of ${formatTokens(catalogLimit)} tokens for ${info.providerID}/${info.modelID}, but this session has sent ${formatTokens(provenSafeInputTokens)} tokens successfully. Magic Context will keep using the larger proven value for its pressure math. If the catalog is wrong for your provider, set provider.<provider-id>.models.<model-id>.limit.context in opencode.json.`,
                                deps.getNotificationParams?.(info.sessionID) ?? {},
                            );
                            // Retry only if the RPC notification could not be enqueued.
                            if (delivery === "sent") {
                                refreshedUpdates.cacheAlertSent = true;
                            }
                        }

                        if (Object.keys(refreshedUpdates).length > 0) {
                            updateSessionMeta(deps.db, info.sessionID, refreshedUpdates);
                        }
                    };

                    // NOTE: the historian trigger decision used to run here on
                    // every message.updated event — but this handler has no
                    // message array, so it re-read the session tail from
                    // opencode.db per streaming delta (~186ms of synchronous
                    // SQLite on a large session, freezing the event loop and
                    // making parallel hooks like tool.definition measure
                    // seconds). The decision moved into the transform
                    // (transform.ts, before prepareCompartmentInjection), which
                    // receives the post-marker tail in memory and runs once per
                    // LLM request — the cadence at which the decision inputs
                    // actually change. This handler keeps usage tracking only.
                }

                updateSessionMeta(deps.db, info.sessionID, updates);
                if (modelKey && updates.observedSafeInputTokens !== undefined) {
                    recordOpenCodeProvenInputFloor(
                        deps.db,
                        info.sessionID,
                        modelKey,
                        updates.observedSafeInputTokens,
                    );
                }
                if (refreshLimitsAfterRecording) {
                    await refreshLimitsAfterRecording();
                }
            } catch (error) {
                sessionLog(info.sessionID, "event message.updated persistence failed:", error);
            }

            // Channel 2 ceiling nudge delivery. Fire on STEP boundaries — both
            // mid-turn ("tool-calls") and turn-end ("stop") assistant events for
            // primaries; the delivery helper rejects terminal subagent runs.
            // Mid-turn delivery is the point of the channel: the reclaimable
            // pile grows WHILE the agent works, and a queued user message is
            // picked up by OpenCode's run loop at the next step boundary
            // (runLoop re-reads the message table every iteration), so the
            // agent gets warned while it can still act this turn — waiting for
            // idle would deliver the warning after all the growth already
            // happened. promptAsync is mid-turn-safe: the in-process client
            // (input.client) coalesces into the in-flight run on OpenCode
            // >= 1.17.7, never splicing mid-prefix. Fires for primaries and
            // subagents alike, but a subagent must still have an active run; it
            // no-ops unless a `pending` intent exists.
            // Fire-and-forget, never blocking the event loop.
            if (
                (info.finish === "stop" || info.finish === "tool-calls") &&
                deps.client &&
                deps.channel1StateBySession &&
                !deps.compactionOff
            ) {
                void deliverChannel2IfPending(deps, info.sessionID);
            }
            return;
        }

        if (input.event.type === "message.removed") {
            const info = getMessageRemovedInfo(input.event.properties);
            if (!info) {
                const sessionId = properties ? resolveSessionId(properties) : null;
                if (sessionId) {
                    sessionLog(
                        sessionId,
                        "event message.removed: no message removal info extracted from event",
                    );
                } else {
                    log(
                        "[magic-context] event message.removed: no message removal info extracted from event",
                    );
                }
                return;
            }

            dropSlot(info.sessionID, "message.removed");
            // A removal can shift the canonical ordinal of every later message.
            forgetRawSessionOrdinalWatermark(info.sessionID);
            deps.onRustWireInvalidated?.(info.sessionID);
            sessionLog(
                info.sessionID,
                `event message.removed: invalidating state for message ${info.messageID}`,
            );

            try {
                cleanupRemovedMessageState(deps, info.sessionID, info.messageID);
                scheduleClearAndReindex(deps.db, info.sessionID, readRawSessionMessages);

                deps.tagger.cleanup(info.sessionID);
                sessionLog(
                    info.sessionID,
                    "event message.removed: invalidated tagger session cache",
                );

                // If the removed message is the compaction marker boundary, remove the marker
                const markerState = getPersistedCompactionMarkerState(deps.db, info.sessionID);
                if (
                    markerState &&
                    (markerState.boundaryMessageId === info.messageID ||
                        markerState.summaryMessageId === info.messageID)
                ) {
                    removeCompactionMarkerForSession(deps.db, info.sessionID);
                    sessionLog(
                        info.sessionID,
                        `event message.removed: cleared compaction marker (boundary or summary message removed)`,
                    );
                }

                // Invalidate this message's cached token contribution so the
                // next transform pass recomputes without stale data.
                clearMessageTokensCache(info.sessionID, info.messageID);
                invalidateTrueRawTokenCache({
                    sessionId: info.sessionID,
                    messageId: info.messageID,
                    reason: "message.removed",
                });

                deps.onSessionCacheInvalidated?.(info.sessionID);
                // The host removed a message (a revert or an edit): the next
                // request differs from the last one on purpose.
                dropServedRecord(info.sessionID, "host_edit");
                sessionLog(
                    info.sessionID,
                    "event message.removed: cleared session injection cache",
                );
            } catch (error) {
                sessionLog(info.sessionID, "event message.removed cleanup failed:", error);
            }
            return;
        }

        if (input.event.type === "session.compacted") {
            const sessionId = resolveSessionId(properties);
            if (!sessionId) {
                return;
            }

            dropSlot(sessionId, "session.compacted");
            // A native compaction rewrote the history the host sends.
            dropServedRecord(sessionId, "native_compaction");
            try {
                deps.compactionHandler.onCompacted(sessionId, deps.db);
            } catch (error) {
                sessionLog(sessionId, "event session.compacted handling failed:", error);
            }
            // Native compaction may have deleted the boundary message — remove our marker
            // to avoid stale/orphaned rows. The next historian run will re-inject if needed.
            try {
                removeCompactionMarkerForSession(deps.db, sessionId);
            } catch (error) {
                sessionLog(sessionId, "event session.compacted marker cleanup failed:", error);
            }
            // Plan v6 §8: a user-driven OpenCode compaction makes any deferred
            // pending marker stale (we no longer own that boundary). CAS-clear
            // any pending blob and reset the degraded-cache counter so the
            // next pass starts fresh.
            try {
                const pending = getPendingCompactionMarkerState(deps.db, sessionId);
                if (pending) {
                    clearPendingCompactionMarkerStateIf(deps.db, sessionId, pending);
                }
            } catch (error) {
                sessionLog(
                    sessionId,
                    "event session.compacted pending-marker cleanup failed:",
                    error,
                );
            }
            resetDegradedCacheCount(sessionId);
            // Compaction restructures messages (deletes/replaces some). Clear the
            // per-message token cache for the whole session so the next transform
            // pass recomputes against the new shape instead of serving stale counts.
            clearMessageTokensCache(sessionId);
            invalidateTrueRawTokenCache({ sessionId, reason: "session.compacted" });
            deps.onSessionCacheInvalidated?.(sessionId);
            return;
        }

        if (input.event.type === "session.deleted") {
            const sessionId = resolveSessionId(properties);
            if (!sessionId) {
                return;
            }

            clearHostTokenBreakdownMemo(deps.db, sessionId);
            forgetSessionIdentityDecision(sessionId);
            dropSlot(sessionId, "session.deleted");
            dropServedRecord(sessionId, "session_deleted");
            clearLkgMeasuredRequest(sessionId);
            notifiedStepBySession.delete(sessionId);
            noteServedRecoveryForOverflowHint(sessionId);
            clearTrackedOpenCodeSession(sessionId);
            try {
                // Commit the retry marker before any deletion work. clearSession removes
                // it in the same transaction as the session data, so a BUSY/rollback
                // leaves a durable retry for the next maintenance tick.
                // Rust cleanup is distinguished in the initial durable write. If the
                // module call fails, the ordinary sweeper must retain both this marker
                // and the session→project binding needed for a project-scoped retry.
                const rustCleanupPending = markSessionCleanupPending(
                    deps.db,
                    sessionId,
                    deps.rustSessionCleanup === true,
                );
                await deps.onSessionDeleted?.(sessionId);
                // A duplicate deletion may arrive after cleanup switches to TypeScript.
                // Preserve host rows until the pending Rust module deletion succeeds.
                if (!rustCleanupPending || deps.rustSessionCleanup === true) {
                    // Read and remove compaction marker BEFORE clearSession destroys session_meta.
                    // Plan v6: pending_compaction_marker_state lives on the same row, so
                    // clearSession's session_meta DELETE wipes it automatically — no
                    // separate CAS-clear needed here.
                    removeCompactionMarkerForSession(deps.db, sessionId);
                    clearSession(deps.db, sessionId, deps.rustSessionCleanup === true, true);
                }
            } catch (error) {
                sessionLog(sessionId, "event session.deleted persistence failed:", error);
            }
            resetDegradedCacheCount(sessionId);
            deps.onSessionCacheInvalidated?.(sessionId);
            deps.contextUsageMap.delete(sessionId);
            newestUsageMessageIdBySession.delete(sessionId);
            deps.tagger.cleanup(sessionId);
            clearTransformDecisionSession(sessionId);
            clearMessageTokensCache(sessionId);
            invalidateTrueRawTokenCache({ sessionId, reason: "session.deleted" });
            return;
        }
    };
}
