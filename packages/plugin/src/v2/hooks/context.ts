import { AsyncLocalStorage } from "node:async_hooks";
import { loadPluginConfigDetailed } from "../../config";
import { isCompactionEnabled, isSmartNoteSurfaceAvailable } from "../../config/agent-disable";
import { logConfigDependencyNotesOnce } from "../../config/dependency-notes";
import { withLiveDreamerOutputCap } from "../../config/live-child-output-cap";
import {
    dreamerRunConfig,
    historianRunConfig,
    pluginConfigReader,
} from "../../config/live-run-config";
import { getProtectedTokensTierOverrides } from "../../config/project-security";
import {
    clearRecompStaging,
    getLastCompartmentEndMessageId,
} from "../../features/magic-context/compartment-storage";
import { summarizeManualDream } from "../../features/magic-context/dreamer/manual-summary";
import {
    userObservationCollectionEnabled,
    userObservationsRequested,
} from "../../features/magic-context/dreamer/task-config";
import { formatUnsupportedDreamTasks } from "../../features/magic-context/dreamer/task-registry";
import {
    createFailClosedController,
    type FailClosedReason,
    formatFailClosedBlockingMessage,
    formatFailClosedBlockingSummary,
    isFailClosedBlockingError,
    shouldBypassFailClosedBlock,
} from "../../features/magic-context/fail-closed-block";
import {
    primeOpenCodeProjectIdentity,
    resolveProjectIdentityForSession,
    setHomeProjectPermission,
} from "../../features/magic-context/memory/project-identity";
import {
    forgetDeletedSessionIndex,
    releaseReconciliationSource,
    scheduleClearAndReindex,
    scheduleIncrementalIndex,
} from "../../features/magic-context/message-index-async";
import { createMessageIndexReconciler } from "../../features/magic-context/message-index-reconcile-client";
import {
    isMeasuredRefusalStatusVeto,
    isPrefixBoundThinkingModel,
} from "../../features/magic-context/overflow-detection";
import {
    type RequestToolsFingerprint,
    v2RequestToolsFingerprint,
    v2ToolDefinitionsHash,
} from "../../features/magic-context/request-tool-definitions";
import { computeHardCacheExpired, createScheduler } from "../../features/magic-context/scheduler";
import { backfillSessionActivity } from "../../features/magic-context/session-activity";
import {
    getOrCreateSessionMeta,
    isDatabasePersisted,
    markSessionCleanupPending,
} from "../../features/magic-context/storage";
import {
    getSchemaFenceRejection,
    openDatabase,
    openDatabaseAsync,
} from "../../features/magic-context/storage-db";
import {
    getPersistedCompactionMarkerState,
    loadPersistedUsage,
    recordOverflowDetected,
} from "../../features/magic-context/storage-meta-persisted";
import {
    clearSession,
    readSessionMeta,
    withdrawSessionCleanup,
} from "../../features/magic-context/storage-meta-session";
import { clearCachedM0 } from "../../features/magic-context/storage-meta-shared";
import {
    owedHostCheckpointHead,
    recordReturningHead,
} from "../../features/magic-context/storage-unserved-rewrite";
import { rebaseSessionCoordinatesAsync } from "../../features/magic-context/store-generation-rebase";
import { createTagger } from "../../features/magic-context/tagger";
import {
    finishTokenCountSidecar,
    withTokenCountSidecar,
} from "../../features/magic-context/token-count-sidecar";
import {
    getCurrentToolSetHash,
    recordToolDefinitionSet,
} from "../../features/magic-context/tool-definition-tokens";
import { stageOpenCodeV2TransformDecision } from "../../features/magic-context/transform-decision-log";
import type { SessionMeta } from "../../features/magic-context/types";
import {
    type HiddenCompletionExecutor,
    HiddenCompletionRefusal,
} from "../../hooks/magic-context/compartment-runner-types";
import { resolveCtxReduceAvailabilityFromMessages } from "../../hooks/magic-context/ctx-reduce-availability";
import { DegradedPassRefusalError } from "../../hooks/magic-context/degraded-pass-refusal";
import {
    deriveHistorianChunkTokens,
    resolveHistorianContextLimit,
    resolveKnownHistorianContextLimit,
} from "../../hooks/magic-context/derive-budgets";
import {
    assertExecutableToolInput,
    createDroppedInputGuard,
    recordToolParameters,
} from "../../hooks/magic-context/dropped-input-guard";
import { clearEmbedSessionState } from "../../hooks/magic-context/embed-session-state";
import { EmergencyFailClosedError } from "../../hooks/magic-context/emergency-fail-closed";
import {
    resolveContextLimit,
    resolveContextWindowGeometry,
    resolveExecuteThresholdDetail,
    resolveModelKey,
    resolveTrustedContextLimit,
} from "../../hooks/magic-context/event-resolvers";
import {
    estimateFinalWireInputTokens,
    estimateFrozenRequestInputTokens,
} from "../../hooks/magic-context/final-wire-token-estimate";
import {
    type HistoryBoundaryRepair,
    repairMissingHistoryBoundary,
} from "../../hooks/magic-context/history-boundary-repair";
import {
    createChatMessageHook,
    createToolExecuteAfterHook,
} from "../../hooks/magic-context/hook-handlers";
import { noteHostCheckpointCommit } from "../../hooks/magic-context/host-checkpoint-ride";
import {
    hostInstructionRowID,
    isCoveredInstructionRow,
    markCoveredInstructionRow,
    markInstructionRowSource,
} from "../../hooks/magic-context/host-served-rows";
import { materializeM0 } from "../../hooks/magic-context/inject-compartments";
import {
    armLatestThinkingRecoveryFromError,
    armThinkingBindingRecoveryFromError,
} from "../../hooks/magic-context/latest-thinking-recovery";
import {
    beginV2LkgRequest,
    clearLkgMeasuredRequest,
    lkgProviderInputTotal,
    noteLkgProviderResponse,
} from "../../hooks/magic-context/lkg-measured-request";
import { lkgReplayLimit, measureLkgReplay } from "../../hooks/magic-context/lkg-replay-fit";
import {
    dropSlot,
    getSlot,
    onSlotDrop,
    sharedLkgEntryDigests,
} from "../../hooks/magic-context/lkg-slot";
import { createModuleToolBackends } from "../../hooks/magic-context/module-tool-backends";
import { resolveOpenCodeProtectedTailBoundary } from "../../hooks/magic-context/protected-tail-boundary";
import {
    isProviderSizeRefusal,
    ProviderRefusalCounts,
    type ProviderRefusalPass,
    snapshotRefusalHistory,
    withProviderRefusalPass,
} from "../../hooks/magic-context/provider-refusal-count";
import { createV2HistorianReader } from "../../hooks/magic-context/raw-historian-read";
import { setBoundedRawMessageProvider } from "../../hooks/magic-context/read-session-chunk";
import {
    estimateTokens,
    preloadTokenizer,
} from "../../hooks/magic-context/read-session-formatting";
import { createM0RenderOptions } from "../../hooks/magic-context/render-options";
import { servedModuleM0Text } from "../../hooks/magic-context/rust-served-m0";
import {
    beginServedRequest,
    commitServedRequest,
    countServedRefusal,
    dropServedRecord,
    forgetServedRecord,
    noteServedRefusal,
} from "../../hooks/magic-context/served-check";
import {
    STORAGE_BUSY_MESSAGE,
    StorageBusyRefusalError,
} from "../../hooks/magic-context/storage-busy-refusal";
import { retirePendingSystemPromptDelivery } from "../../hooks/magic-context/system-prompt-delivery";
import { createSystemPromptHashHandler } from "../../hooks/magic-context/system-prompt-hash";
import type { MessageLike } from "../../hooks/magic-context/tag-messages";
import { clearTailHygieneSnapshot } from "../../hooks/magic-context/tail-hygiene-walk";
import {
    createTransform,
    rendersCompartmentHistory,
    type TransformDeps,
} from "../../hooks/magic-context/transform";
import {
    isClearlyOverWindow,
    UnmanagedOverWindowError,
} from "../../hooks/magic-context/unmanaged-over-window";
import { UnresolvedHistoryBoundaryError } from "../../hooks/magic-context/unresolved-history-boundary";
import { scheduleAfterBootQuiet } from "../../plugin/boot-quiet";
import { createDreamTimerModuleClient } from "../../plugin/dream-timer-module-client";
import {
    createMessagesTransformHandler,
    tryMessagesTransformLkgReplay,
} from "../../plugin/messages-transform";
import { registerRpcHandlers } from "../../plugin/rpc-handlers";
import {
    hideSubagentTools,
    removePrimaryOnlyTools,
    storedSubagentMode,
} from "../../plugin/subagent-tool-policy";
import { BoundedSessionMap } from "../../shared/bounded-session-map";
import { getDataDir, getMagicContextStorageDir } from "../../shared/data-path";
import { getErrorMessage } from "../../shared/error-message";
import { recordHostSqliteRuntime } from "../../shared/host-sqlite-runtime";
import { log, sessionLog } from "../../shared/logger";
import { resolveHistorianModel } from "../../shared/model-resolution";
import {
    isSaneLimit,
    refreshModelLimitsFromApi,
    resolveLimit,
    setOutputReserveConfig,
    useV2DraftModelLimits,
} from "../../shared/models-dev-cache";
import { detectOpenCode2Conflicts } from "../../shared/opencode2-conflicts";
import type { PromptSurfaceConfig } from "../../shared/prompt-surface";
import {
    ACTIVE_TOOL_IDS,
    createPromptSurfaceRuntime,
    type PromptSurfaceRuntime,
} from "../../shared/prompt-surface-runtime";
import { pushLiveNotification, pushNotification } from "../../shared/rpc-notifications";
import { MagicContextRpcServer } from "../../shared/rpc-server";
import {
    type Database,
    isTransientSqliteError,
    withAsyncPrivilegedWriter,
    withoutSqliteTransformPass,
    withSqliteTransformPass,
} from "../../shared/sqlite";
import { renderUserFacingFailure, userFacingFailureCode } from "../../shared/user-facing-codes";
import {
    CTX_MEMORY_CURATE_TOOL_NAME,
    DREAMER_ONLY_MEMORY_TOOL_NAMES,
} from "../../tools/ctx-memory/constants";
import { CTX_NOTE_DESCRIPTION, withoutSmartNoteText } from "../../tools/ctx-note/constants";
import { CTX_NOTE_LIGHT_DESCRIPTION } from "../../tools/light-descriptions";
import { applyJsonSchemaParameterDescriptions } from "../../tools/parameter-descriptions";
import { createV2RustCompactionMarkerStrategy, trimToRecordedBoundary } from "../fold/boundary";
import {
    cutOffRenderer,
    cutOffSpans,
    forgetCoveredCutOffRows,
    hostLeavesOutCutOffParts,
    joinReclaims,
    reclaimCutOffRows,
    recordCutOffCheckpoint,
    takeCutOffNotes,
} from "../fold/cut-off-rows";
import { rememberHostMedia } from "../fold/host-media";
import { HostFoldIdle, publishedHistoryCanRide } from "../fold/idle";
import {
    type InstructionsLeftOut,
    isLeftOutInstruction,
    lowerRetiredInstructionThrough,
    reclaimInstructionRows,
    retiredLiveInstructionIDs,
    retryRetiredInstructionLowering,
    type SupersessionRow,
} from "../fold/instruction-supersession";
import { stageManualBaseline } from "../fold/manual-baseline";
import { v2CompactionMarkerStrategy } from "../fold/markers";
import { nativeFoldCache } from "../fold/memory-cache";
import {
    bindNativeRowID,
    copyNativeInput,
    forgetNativeFoldProvenance,
    isLocalCheckpoint,
    NativeFoldReplay,
    nativeRowID,
    nativeRowSequence,
} from "../fold/native-replay";
import { controlKey, effortPart, rememberedControlKey } from "../fold/native-replay-v3";
import {
    boundToCheckpoint,
    FoldOwner,
    foldDigest,
    ownsCheckpoint,
    stripCheckpointRecentContext,
} from "../fold/owner";
import { hasUnsummarizedBlocks } from "../fold/partial-boundary";
import { HostFoldPolicy, type RunningLegacyRecovery } from "../fold/policy";
import { readerRestoreMedia, restoreRow, unavailableAttachmentLog } from "../fold/restore";
import {
    CHECKPOINT_NOTE,
    hasFoldSummary,
    isCheckpointNote,
    isHistoryHead,
    RAW_HISTORY_ACCOUNT,
    withRecordedHead,
} from "../fold/summary";
import { seedV2ForkFromParent, sessionHasMagicContextState } from "../fork-inheritance";
import { cleanupLegacyHiddenChildren } from "../hidden-child-cleanup";
import { isLiveHiddenChild, nativeSessionRemove } from "../hidden-child-native";
import { createHiddenChildSweeper, HIDDEN_CHILD_SWEEP_INTERVAL_MS } from "../hidden-child-sweep";
import {
    createLateHiddenExecutor,
    createV2HiddenCompletionExecutor,
    settleWithin,
    type V2HiddenCompletionExecutor,
} from "../hidden-completion";
import { HiddenModelActivity, waitForEventSubscriptionRetry } from "../hidden-model-activity";
import { V2MessageTimesCache } from "../message-times";
import { SHUTDOWN_WAIT_MS, shutdownTurn } from "../shutdown-budget";
import {
    gaDatabasePath,
    gaStorePaths,
    RAW_MESSAGE_TYPES,
    type V2StoreReader,
    V2StoreReaderPool,
} from "../store-reader";
import {
    clearSyntheticCandidates,
    deliverPendingChannel2,
    deliverSynthetic,
    isAdmittedSynthetic,
    observeSyntheticAdmissionEvent,
    syntheticCandidates,
} from "./channel2";
import { createCodeModeCallTracker } from "./code-mode-calls";
import { registerV2Commands } from "./commands";
import { stripCopiedTagNotation } from "./copied-tag-notation";
import { DeletedSessionTombstones } from "./deleted-session-tombstones";
import { resolveManualDreamTask, runManualDreamNow } from "./dream-manual";
import { registerV2DreamScheduleTimer } from "./dream-timer";
import { startDreamTrigger } from "./dream-trigger";
import { createV2EmbeddingScope } from "./embedding-lifecycle";
import { readForkHistoryGap } from "./fork-history-status";
import { generateReplayAnchor, V2GenerateReplay } from "./generate";
import {
    HiddenChildHook,
    hiddenRemoteAddressRefusal,
    hiddenToolCallRefusal,
    registerHiddenChildAgents,
} from "./hidden-child";
import { hiddenTerminalError } from "./hidden-terminal-error";
import { readOpenCode2RefusalMessage, V2HttpRefusalCounts } from "./http-refusal-count";
import {
    hasDeclaredImages,
    hasPostHookImageBudget,
    type ImageBudgetModel,
    imageBudgetToolTokenDeltas,
    projectImageBudget,
    untrimmedImageTokenOverhead,
} from "./image-budget";
import { type V2LkgCheckpointHead, type V2LkgHostInput, V2LkgSystemReplay } from "./lkg-system";
import { lastRequestLackedHistoryHead } from "./missing-history-head";
import { modelFacingToolText } from "./model-facing-tool-text";
import {
    catalogProvidersPayload,
    modelLimitCacheWarm,
    warmModelLimitCacheFromCatalog,
} from "./model-limit-cache";
import { notifyV2ProviderOverflow, V2OverflowRecovery } from "./overflow-recovery";
import {
    adaptPayload,
    finishRestoredMedia,
    HEAD_IDS,
    projectRequestSizingMessages,
} from "./payload";
import { interruptBeforeProvider, V2ContextRefusal } from "./refusal";
import { RestoredRowCache } from "./restore-rows";
import { V2RevertMessageCleanup } from "./revert-message-state";
import { createV2RpcLiveSessionState } from "./rpc-live-state";
import { createV2RustRefusalRecovery, resolveV2RustModeModuleClient } from "./rust-mode";
import { hasRequiredSessionAPI, OPENCODE2_SESSION_API_NOTICE } from "./session-api-gate";
import { restoreSessionOriginNotes } from "./session-origin-note";
import { runV2SessionProjectBackfill } from "./session-project-backfill";
import { reportV2StartupConfigWarnings } from "./startup-config-notice";
import { createV2StorageGate, probeV2StorageAtBoot, startV2StorageRecovery } from "./storage-gate";
import {
    dropStorageNotices,
    formatStorageRecoveryNotice,
    formatStorageRefusalNotice,
    hasStorageNoticeShape,
    isCopiedStorageNotice,
    STORAGE_NOTICE_PREFIX,
    storageNoticeHasNewInput,
} from "./storage-notice";
import {
    createV2RawMessageProvider,
    createV2RawMessageReader,
    readAllV2RawMessagesForConversion,
    readV2RawMessagePagesForConversion,
    resolveV2BoundaryUserMessage,
    servedBoundaryRow,
} from "./store";
import { bindV2SystemPromptResponse } from "./system-prompt-response";
import { registerTools } from "./tools";
import { bindV2TransformDecision } from "./transform-decision-binding";
import { createV2AutoEmbedSession, createV2TransformFeatureDeps } from "./transform-features";
import type { SessionContext, V2Context, V2Message } from "./types";
import { persistV2UsageReading } from "./usage-persist";
import { resolveUsageReading } from "./usage-reading";

class V2LkgAdmissionReplay extends Error {}

/**
 * After a host fold the request starts with the host's checkpoint message in
 * place of the history head message (m[0]): the summary inside the checkpoint
 * is replaced by the head's text, and the head's other parts move to the
 * second head message. Returns whether it applied; it needs the head message
 * in the draft. `head.checkpoint` is used as the served message.
 */
function applyCheckpointHead(draft: SessionContext, head: V2LkgCheckpointHead): boolean {
    const { checkpoint, submitted } = head;
    const first = draft.messages.find((message) => message.id === HEAD_IDS[0]);
    const baseline = first?.content.find((part) => part.type === "text")?.text;
    if (typeof baseline !== "string") {
        // A migrated host window may contain only its checkpoint. With no raw
        // tail the shared transform has no head to replace, but the checkpoint
        // is still the only account of the earlier conversation. One that
        // stores the note serves the head recorded for it, as before the note.
        draft.messages.unshift(withRecordedHead(checkpoint, submitted, head.head));
        return true;
    }
    for (const part of checkpoint.content)
        if (part.type === "text" && typeof part.text === "string") {
            // A function replacement keeps `$&`, `$'` and the like in the head literal.
            part.text = part.text.replace(
                `<summary>\n${submitted}\n</summary>`,
                () => `<summary>\n${baseline}\n</summary>`,
            );
        }
    const volatile = draft.messages.find((message) => message.id === HEAD_IDS[1]);
    if (volatile && first)
        volatile.content.push(...first.content.filter((part) => part.type !== "text"));
    draft.messages.splice(
        0,
        draft.messages.length,
        checkpoint,
        ...draft.messages.filter((message) => message !== first),
    );
    return true;
}

/** Use the same head replacement as delivery without editing the saved checkpoint. */
function renderCheckpointForSizing(
    draft: SessionContext,
    messages: V2Message[],
    head: V2LkgCheckpointHead | null | undefined,
) {
    const sizingDraft = { ...draft, messages };
    if (head)
        applyCheckpointHead(sizingDraft, { ...head, checkpoint: structuredClone(head.checkpoint) });
    return sizingDraft;
}

/**
 * Whether a host checkpoint may be served as the carrier of earlier history. One
 * whose stored text is a note stands for history only through the head its fold
 * record kept; without that head it would put the note where history belongs, so
 * the pass restores the rows instead and renders its own history head.
 */
function servableCarrier(stored: string, head: string | undefined): boolean {
    return !isCheckpointNote(stored) || head !== undefined;
}

export function bindKeptInstructionCoordinates(
    messages: readonly V2Message[],
    incoming: V2Message | undefined,
    reader: Pick<V2StoreReader, "instructionRowsThrough" | "latestSequence" | "sequencesForIds">,
    sessionID: string,
    /** Rows that cannot be among `messages`, although one with the same text can. */
    absent: (row: { type: string; id: string; seq: number }) => boolean = () => false,
): ReturnType<V2StoreReader["instructionRowsThrough"]> {
    const rows = reader.instructionRowsThrough(sessionID, reader.latestSequence(sessionID));
    const visible = (message: V2Message) => message !== incoming && !effortPart(message);
    const ids = new Set<string>();
    for (const message of messages) {
        if (!visible(message)) continue;
        const id = nativeRowID(message);
        if (id) ids.add(id);
    }
    const sequences = reader.sequencesForIds(sessionID, [...ids]);
    let previous: number | undefined;
    let pending: V2Message[] = [];
    const matches = (message: V2Message | undefined, row: (typeof rows)[number] | undefined) =>
        message?.role === "system" &&
        message.content.length === 1 &&
        message.content[0]?.type === "text" &&
        message.content[0].text === row?.data.text;
    const bindRow = (message: V2Message, row: (typeof rows)[number]) => {
        bindNativeRowID(message, row.id, row.seq);
        // The same message object can appear again later in the walk, now with an id.
        sequences.set(row.id, row.seq);
    };
    const bind = (next?: number) => {
        if (!pending.length) return;
        const candidates = rows.filter(
            (row) =>
                !absent(row) &&
                (previous === undefined || row.seq > previous) &&
                (next === undefined || row.seq < next),
        );
        // Kept history is an ordered suffix. Between two visible source IDs it
        // is contiguous; at its leading edge use the suffix before the next ID.
        // The text only verifies that structural alignment, never defines identity.
        const selected =
            previous === undefined
                ? candidates.slice(-pending.length)
                : next === undefined
                  ? candidates.slice(0, pending.length)
                  : candidates;
        if (
            selected.length === pending.length &&
            selected.every((row, index) => matches(pending[index], row))
        ) {
            selected.forEach((row, index) => {
                const message = pending[index];
                if (message) bindRow(message, row);
            });
        } else {
            // A hole (rows a native fold retired) breaks that window. Then bind
            // only a row every order-preserving text match places on the same
            // candidate: its earliest and latest placements agree. Rows with
            // equal text elsewhere in the window, or no match, stay unbound.
            const earliest: number[] = [];
            let at = 0;
            for (const message of pending) {
                while (at < candidates.length && !matches(message, candidates[at])) at++;
                earliest.push(at++);
            }
            const latest: number[] = [];
            at = candidates.length - 1;
            for (let index = pending.length - 1; index >= 0; index--) {
                while (at >= 0 && !matches(pending[index], candidates[at])) at--;
                latest[index] = at--;
            }
            if (earliest.every((position) => position < candidates.length))
                pending.forEach((message, index) => {
                    const row = candidates[earliest[index]];
                    if (row && earliest[index] === latest[index]) bindRow(message, row);
                });
        }
        pending = [];
    };
    for (const message of messages) {
        if (!visible(message)) continue;
        const id = nativeRowID(message);
        const seq = id ? sequences.get(id) : undefined;
        if (seq !== undefined) {
            bind(seq);
            previous = seq;
        } else if (
            !id &&
            message.role === "system" &&
            message.content.length === 1 &&
            message.content[0]?.type === "text"
        )
            pending.push(message);
    }
    bind();
    return rows;
}

function controlSuffixKeys(
    messages: readonly V2Message[],
    skip?: V2Message,
): Map<V2Message, string> {
    const keys = new Map<V2Message, string>();
    let before: string | undefined;
    let occurrence = 0;
    for (let index = messages.length - 1; index >= 0; index--) {
        const message = messages[index];
        if (!message || message === skip) continue;
        const part = effortPart(message);
        if (part) {
            if (before)
                keys.set(
                    message,
                    JSON.stringify({
                        before,
                        occurrence: occurrence++,
                        effort: part.effort,
                        previous: part.previous,
                    }),
                );
        } else if (
            !(message.role === "system" && message.content.some((p) => p.type === "tools"))
        ) {
            before = nativeRowID(message);
            occurrence = 0;
        }
    }
    return keys;
}

function restoreNativeCheckpointInput(
    messages: readonly V2Message[],
    incoming: V2Message,
    restored: readonly V2Message[],
    reader: V2StoreReader,
    sessionID: string,
): V2Message[] {
    bindKeptInstructionCoordinates(messages, incoming, reader, sessionID);
    const present = new Set(messages.flatMap((message) => nativeRowID(message) ?? []));
    const currentControls = new Map<string, number>();
    const currentSuffixKeys = controlSuffixKeys(messages, incoming);
    const restoredSuffixKeys = controlSuffixKeys(restored);
    const leadingControls = new Set<string>();
    let after: string | undefined;
    for (const message of messages) {
        const part = effortPart(message);
        if (part) {
            // At the kept suffix's leading edge the left source row is hidden.
            // Align controls backwards from the next source row instead, so equal
            // controls at different positions remain distinct occurrences.
            const suffixKey = currentSuffixKeys.get(message);
            if (!after && suffixKey) {
                leadingControls.add(suffixKey);
                continue;
            }
            const key = controlKey({
                after,
                effort: part.effort as string | undefined,
                previous: part.previous as string | undefined,
            });
            currentControls.set(key, (currentControls.get(key) ?? 0) + 1);
        } else if (message !== incoming && nativeRowID(message)) after = nativeRowID(message);
    }
    const hidden = restored.filter((message) => {
        const suffixKey = restoredSuffixKeys.get(message);
        if (suffixKey && leadingControls.delete(suffixKey)) return false;
        const key = rememberedControlKey(message);
        const count = key ? (currentControls.get(key) ?? 0) : 0;
        if (key && count > 0) {
            currentControls.set(key, count - 1);
            return false;
        }
        const id = nativeRowID(message);
        return !id || !present.has(id);
    });
    const at = messages.indexOf(incoming);
    return [...messages.slice(0, at), ...hidden, ...messages.slice(at + 1)];
}

function latestDraftAssistantID(messages: readonly V2Message[]): string | undefined {
    for (let index = messages.length - 1; index >= 0; index--) {
        const message = messages[index];
        if (message?.role === "assistant" && message.id) return message.id;
    }
}

function adaptSizingMessages(draft: SessionContext) {
    return adaptPayload({
        ...draft,
        // The adapter excludes the synthetic heads by ID. Count them in the
        // sizing copy, since OpenCode still sends their content.
        messages: draft.messages.map((message) =>
            HEAD_IDS.some((id) => message.id === id) ? { ...message, id: undefined } : message,
        ),
    }).messages;
}

function requestSizingInput(draft: SessionContext, budgetedMessages?: V2Message[]) {
    let toolDefinitionTokens = 0;
    for (const tool of Object.values(draft.tools)) {
        const schema = JSON.stringify(tool.input);
        if (schema === undefined)
            throw new Error("Checkpoint request has an unserializable tool schema");
        toolDefinitionTokens += estimateTokens(tool.description) + estimateTokens(schema);
    }
    return {
        messages: budgetedMessages
            ? projectRequestSizingMessages(draft, budgetedMessages)
            : adaptSizingMessages(draft),
        toolDefinitionTokens,
        systemPromptTokens: estimateTokens(JSON.stringify(draft.system)),
        providerID: draft.model.providerID,
        modelID: draft.model.id,
        agentName: draft.agent,
        sessionId: draft.sessionID,
    };
}

function estimateCheckpointRequest(
    draft: SessionContext,
    budgetedMessages?: V2Message[],
    sizeUntrimmed = false,
) {
    return estimateFinalWireInputTokens(
        requestSizingInput(draft, budgetedMessages),
        sizeUntrimmed ? untrimmedImageTokenOverhead(draft.messages) : undefined,
    );
}

/**
 * The text a checkpoint adds around the history head when it takes the head's
 * place after the shared transform (applyCheckpointHead): the checkpoint
 * message with its summary emptied, since the head's own text fills it. A pass
 * in overflow or model-shrink recovery adds this to the request it counts
 * before sending. Undefined when it cannot be counted.
 */
function estimateCheckpointFraming(
    draft: SessionContext,
    checkpoint: V2Message,
    submitted: string,
): number | undefined {
    const framing = structuredClone(checkpoint);
    for (const part of framing.content)
        if (part.type === "text" && typeof part.text === "string")
            part.text = part.text.replace(
                `<summary>\n${submitted}\n</summary>`,
                "<summary>\n\n</summary>",
            );
    try {
        const estimate = estimateFinalWireInputTokens({
            messages: adaptPayload({ ...draft, messages: [framing] }).messages,
            toolDefinitionTokens: 0,
            systemPromptTokens: 0,
            providerID: draft.model.providerID,
            modelID: draft.model.id,
            agentName: draft.agent,
            sessionId: draft.sessionID,
        });
        return estimate.pressureTokens ?? estimate.tokens;
    } catch {
        return undefined;
    }
}

// The event stream can trail the terminal store row by a scheduler tick; keep failure surfacing fast.
const HIDDEN_SESSION_ERROR_GRACE_MS = 50;
/**
 * How long the disposer waits for cancelled hidden runs to release the store
 * reader pool. Short, because OpenCode holds every session's new turns while a
 * plugin reloads.
 */
const STORE_POOL_DISPOSE_WAIT_MS = 1_000;

class V2ReloadRefusal extends V2ContextRefusal {
    constructor(options?: ErrorOptions) {
        super(
            `Magic Context was reloading [${userFacingFailureCode("transform_pass_degraded")}]. Your message is kept and is sent with your next message.`,
            options,
        );
    }
}

export function isBlockingV2TransformError(error: unknown): boolean {
    return (
        error instanceof EmergencyFailClosedError ||
        error instanceof UnresolvedHistoryBoundaryError ||
        error instanceof UnmanagedOverWindowError ||
        error instanceof DegradedPassRefusalError ||
        isFailClosedBlockingError(error)
    );
}

/**
 * Check the history boundary against the host store before a pass restores or
 * trims against it, and re-anchor it when the store proves it gone. Absence is
 * proven only by the store answering "no such row" for a session it holds rows
 * for; a session the store has no rows for proves nothing. A failed check never
 * blocks the turn: the pass goes on as before, and the request-size guard in
 * the transform still stops an untrimmed request that would not fit.
 */
export function checkHistoryBoundary(
    db: Database,
    reader: Pick<V2StoreReader, "earliestSequence" | "sequenceForId">,
    sessionID: string,
): HistoryBoundaryRepair | undefined {
    try {
        const storeHasSession = reader.earliestSequence(sessionID) !== undefined;
        return repairMissingHistoryBoundary({
            db,
            sessionId: sessionID,
            isInHostStore: (messageId) =>
                storeHasSession ? reader.sequenceForId(sessionID, messageId) !== undefined : null,
            onRetire: () => () => {
                clearRecompStaging(db, sessionID);
                return undefined;
            },
        });
    } catch (error) {
        sessionLog(sessionID, "history boundary check failed; continuing without repair", error);
        return undefined;
    }
}

function newBaselineStartAfter(
    db: Database,
    reader: Pick<V2StoreReader, "earliestSequence" | "sequenceForId">,
    sessionID: string,
    cached: { id: string | null; hasBytes: number } | null,
    compactionOff: boolean,
): string | null | undefined {
    if (cached?.id != null) return undefined;
    // The managed hook resolves the session mode before restoring history. An
    // unknown mode cannot prove that this pass will render the summary head.
    const isSubagent = storedSubagentMode(db, sessionID);
    if (isSubagent === undefined || !rendersCompartmentHistory(isSubagent, compactionOff))
        return undefined;
    // A frozen null boundary covers nothing. Give the transform all the rows;
    // only a refresh that actually renders new history may then trim them.
    if (cached?.hasBytes)
        return reader.earliestSequence(sessionID) === undefined ? undefined : null;
    const newest = db
        .prepare(
            "SELECT end_message_id AS id, rebase_status AS status FROM compartments WHERE session_id = ? ORDER BY sequence DESC LIMIT 1",
        )
        .get(sessionID) as { id: string | null; status: string } | null;
    // No summary at all is different from a summary with no usable end ID.
    // Only the former proves that the new history head will cover no rows.
    if (!newest && reader.earliestSequence(sessionID) !== undefined) return null;
    if (
        newest?.id &&
        newest.status !== "unresolved" &&
        reader.sequenceForId(sessionID, newest.id) !== undefined
    )
        return newest.id;
    return undefined;
}

/**
 * Cache the directory the host bound a session to, looked up once per session.
 *
 * On OpenCode 1 the shared transform asks the SDK client for this and records
 * the session-to-project binding (`session_projects`) only when the host
 * answered. OpenCode 2 gives plugins no SDK client, so without this lookup the
 * transform always fell back to the launch directory, never recorded a binding,
 * and the Dashboard found no project for any OpenCode 2 session. The session's
 * directory is fixed at creation, so one successful answer is kept for the
 * session's lifetime; a failed lookup is retried on the next pass.
 */
export async function cacheV2SessionDirectory(
    session: Pick<V2Context["session"], "get">,
    sessionID: string,
    directories: Map<string, string>,
): Promise<void> {
    if (directories.has(sessionID)) return;
    try {
        const directory = (await session.get({ sessionID }))?.location?.directory;
        if (typeof directory === "string" && directory.length > 0) {
            directories.set(sessionID, directory);
        }
    } catch (error) {
        sessionLog(
            sessionID,
            "v2 session directory lookup failed; using the launch directory:",
            error,
        );
    }
}

interface V2ContextPass {
    sessionID: SessionContext["sessionID"];
    refused: boolean;
    checkpointSequence?: number;
    /** `checkpointSequence` when that checkpoint is a local one (isLocalCheckpoint). */
    localCheckpointSequence?: number;
    checkpointCoveredThrough?: number;
    legacyCoveredReclaimPermitted?: boolean;
    stageLegacyRetirement?: () => void;
    commitHostShapeRepair?: (visibleIDs: ReadonlySet<string>) => void;
    storageNoticeWake?: boolean;
    recoveredCheckpointID?: string;
    nativeReplayCheckpointID?: string;
    restoredAfterSummaryId?: string;
    servedInstructionIDs?: ReadonlySet<string>;
    legacyCarrier?: ServedLegacyCarrier;
    loggedUncoveredFloor?: boolean;
    checkpointWithoutTail?: string;
}

interface ServedLegacyCarrier {
    source: string;
    id: string;
    seq: number;
    summaryDigest: string;
}

interface RecoveredInstructions {
    checkpointID: string;
    coveredInstructionIDs: ReadonlySet<string>;
}

const contextPass = new AsyncLocalStorage<V2ContextPass>();

/** What the host's model catalog says about one model's image input. */
interface ImageBudgetCatalogRow {
    imageInput: boolean;
    runtimeProvider: string | undefined;
}

/** The catalog row one managed pass held for its model when it started. */
interface KeptImageBudgetRow {
    key: string;
    model: ImageBudgetCatalogRow;
}

function noteCheckpointWithoutTail(
    sessionID: string,
    cut: ReturnType<V2StoreReader["latestCompaction"]>,
    incoming: V2Message | undefined,
    messageCount: number,
): void {
    const pass = contextPass.getStore();
    if (pass?.sessionID !== sessionID) return;
    // For a checkpoint record at exactly this cut, replay starts at the
    // checkpoint row itself and no stored row follows it, so the transform
    // shared with OpenCode 1 has no rows to build the history block from. A
    // checkpoint from an older version may carry its own summary or
    // transcript; our fixed checkpoint note carries no history.
    pass.checkpointWithoutTail =
        cut && incoming && messageCount === 1 && !isCheckpointNote(cut.data.summary)
            ? cut.id
            : undefined;
}

function withV2ContextPass<T>(
    sessionID: SessionContext["sessionID"],
    run: (pass: V2ContextPass) => Promise<T>,
): Promise<T> {
    const pass = { sessionID, refused: false };
    return withTokenCountSidecar(sessionID, () =>
        withSqliteTransformPass(() => contextPass.run(pass, () => run(pass))),
    );
}

/**
 * A primary pre-provider refusal on OpenCode 2 ends the turn with `session.interrupt`, which
 * the host records as a bare `outcome: "interrupted"` row: no error text reaches the
 * transcript, and under `opencode service` the server's stderr goes nowhere. The only
 * durable record of why a turn died is this log line, so it is written before the
 * interrupt is attempted.
 */
function refuseBeforeProvider(
    session: Pick<V2Context["session"], "interrupt">,
    sessionID: SessionContext["sessionID"],
    arm: string,
    cause?: unknown,
): Promise<void> {
    const pass = contextPass.getStore();
    if (pass?.sessionID === sessionID) pass.refused = true;
    const detail =
        cause instanceof Error
            ? `${cause.name}: ${cause.message}`
            : cause === undefined
              ? ""
              : String(cause);
    sessionLog(
        sessionID,
        `v2 refusal: interrupting the turn before the provider request arm=${arm}${detail ? ` cause=${JSON.stringify(detail.slice(0, 500))}` : ""}`,
    );
    // The interrupted turn reaches no provider: the served record stays as it is.
    noteServedRefusal(sessionID);
    return interruptBeforeProvider(session, sessionID);
}

export function createHostSeams(
    context: V2Context,
    readAllForConversion: TransformDeps["hostRawMessages"] & {},
    reconciliationSource: NonNullable<TransformDeps["hostMessageReconciliationSource"]>,
    liveModels: NonNullable<TransformDeps["liveModelBySession"]>,
): Required<
    Pick<
        TransformDeps,
        | "hostRawMessages"
        | "hostMessageReconciliationSource"
        | "hostPrepareRawOrdinals"
        | "hostProtectedTailBoundary"
        | "hostModelFallback"
        | "getModelKey"
        | "hostRefusalNotice"
        | "hostRefuse"
    >
> {
    return {
        hostRawMessages: readAllForConversion,
        hostMessageReconciliationSource: reconciliationSource,
        // The OpenCode 2 reader already knows each message's position in the
        // session. The default warm-up indexes OpenCode 1's SQLite database,
        // which is a different store and cannot prepare this reader's messages.
        hostPrepareRawOrdinals: async () => true,
        hostProtectedTailBoundary: (args) =>
            resolveOpenCodeProtectedTailBoundary({
                ...args,
                cacheNamespace: `opencode2:${args.sessionId}`,
            }),
        // Draft-backed: v2 never reconstructs the live model from message.updated.
        hostModelFallback: (sessionID) => liveModels.get(sessionID) ?? null,
        // The shared scheduler and historian pressure bands read this callback,
        // not liveModelBySession directly. Resolve on each pass so the draft's
        // model is authoritative before any usage arrives and after a switch.
        getModelKey: (sessionID) => {
            const model = liveModels.get(sessionID);
            return resolveModelKey(model?.providerID, model?.modelID);
        },
        hostRefusalNotice: async (_client, sessionID, message) => {
            pushNotification("toast", { message, variant: "error" }, sessionID);
            await deliverSynthetic(context, sessionID, message);
        },
        hostRefuse: (_client, sessionID) =>
            refuseBeforeProvider(
                context.session,
                sessionID as SessionContext["sessionID"],
                "transform-fail-closed",
            ),
    };
}

type V2ThresholdConfig = Pick<
    ReturnType<typeof loadPluginConfigDetailed>["config"],
    "execute_threshold_percentage" | "execute_threshold_tokens"
>;

/**
 * The execute thresholds the shared transform and its scheduler read, built the way the
 * OpenCode 1 hook builds them: the percentage and the absolute token threshold, which
 * overrides the percentage when set. Like OpenCode 1, both are read once at startup.
 */
export function createV2ThresholdDeps(
    config: V2ThresholdConfig,
): Pick<TransformDeps, "scheduler" | "executeThresholdPercentage" | "executeThresholdTokens"> {
    return {
        scheduler: createScheduler({
            executeThresholdPercentage: config.execute_threshold_percentage,
            executeThresholdTokens: config.execute_threshold_tokens,
        }),
        executeThresholdPercentage: config.execute_threshold_percentage,
        executeThresholdTokens: config.execute_threshold_tokens,
    };
}

/**
 * Record why a turn is about to be refused before the model is called.
 *
 * When reading the host store or the context database fails, the turn is treated
 * as unsafe and interrupted before the provider request. The host then stores the
 * turn as interrupted and the user simply never receives a reply — there is no
 * error on screen and no assistant message. Without this line the reason exists
 * only in OpenCode's own server log, so the Magic Context log that users are
 * asked for during a support request says nothing about why their turn died
 * (issue #493, where a store the OpenCode 2 host had migrated from OpenCode 1
 * was refused by the v2 store reader and every turn ended in silence).
 */
export function reportPreProviderRefusal(sessionID: string, error: unknown): void {
    sessionLog(
        sessionID,
        `v2 refusing this turn before the model call: the context could not be read: ${getErrorMessage(error)}`,
    );
}

/** Accept both a raw model array and the 2.0.5 `{ data }` list payload. */
export function catalogModels(
    listed: unknown,
    draftModel?: SessionContext["model"],
): Array<{
    id: string;
    providerID: string;
    limit: { context: number; input?: number; output?: number };
}> {
    const rows = Array.isArray(listed)
        ? listed
        : listed && typeof listed === "object" && Array.isArray((listed as { data?: unknown }).data)
          ? (listed as { data: unknown[] }).data
          : [];
    const models = rows.flatMap((row) => {
        if (!row || typeof row !== "object") return [];
        const model = row as {
            id?: unknown;
            providerID?: unknown;
            limit?: { context?: unknown; input?: number; output?: number };
        };
        if (typeof model.id !== "string" || typeof model.providerID !== "string") return [];
        const contextLimit = model.limit?.context;
        if (typeof contextLimit !== "number" || !Number.isFinite(contextLimit)) return [];
        return [
            {
                id: model.id,
                providerID: model.providerID,
                limit: { ...model.limit, context: contextLimit },
            },
        ];
    });
    const draftContextLimit = draftModel?.limit?.context;
    if (
        draftModel &&
        typeof draftContextLimit === "number" &&
        Number.isFinite(draftContextLimit) &&
        draftContextLimit > 0
    ) {
        const key = `${draftModel.providerID}/${draftModel.id}`;
        const byKey = new Map(models.map((model) => [`${model.providerID}/${model.id}`, model]));
        byKey.set(key, {
            id: draftModel.id,
            providerID: draftModel.providerID,
            limit: { ...draftModel.limit, context: draftContextLimit },
        });
        return [...byKey.values()];
    }
    return models;
}

export function removeDreamerOnlyTools(
    draft: SessionContext,
    ids: readonly (typeof DREAMER_ONLY_MEMORY_TOOL_NAMES)[number][] = DREAMER_ONLY_MEMORY_TOOL_NAMES,
): void {
    if (!draft.tools) return;
    for (const id of ids) delete draft.tools[id];
}

/** Rewrite Magic Context ctx_* tool descriptions for this draft's model. */
export function applyV2PromptSurfaceTools(
    draft: SessionContext,
    runtime: PromptSurfaceRuntime,
    config: PromptSurfaceConfig | undefined,
    smartNotesEnabled = true,
): void {
    if (!draft.tools) return;
    const modelKey = `${draft.model.providerID}/${draft.model.id}`;
    const registration = runtime.resolveRegistration(config, modelKey);
    for (const id of ACTIVE_TOOL_IDS) {
        const tool = draft.tools[id];
        if (!tool) continue;
        tool.description =
            id === "ctx_note" && !smartNotesEnabled
                ? withoutSmartNoteText(
                      registration.preset === "light"
                          ? CTX_NOTE_LIGHT_DESCRIPTION
                          : CTX_NOTE_DESCRIPTION,
                  )
                : registration.descriptionFor(id, tool.description);
        applyJsonSchemaParameterDescriptions(
            id,
            tool.input,
            registration.preset,
            smartNotesEnabled,
        );
    }
}

/**
 * Measure the tool definitions visible to this session's context hook.
 *
 * OpenCode 1 measures the same thing through its `tool.definition` hook; OpenCode 2 has no such
 * hook, but the request draft carries the whole tool set, so the draft is the measurement seam.
 * This runs after the per-model descriptions have been applied, so what is counted is what goes on
 * the wire, and it is keyed by the same {provider, model, agent} triple the status and sidebar
 * handlers look the measurement up by.
 *
 * The draft is the request's exact tool set, so it replaces the route's measured set and becomes
 * this session's figure: a tool an earlier request carried, or another session's request carried,
 * does not count toward this request's size.
 *
 * Measuring changes no served byte. The names-only measurement hash remains attribution;
 * the separate request-definition hash is captured by the managed context hook.
 */
export function recordV2ToolDefinitions(draft: SessionContext): void {
    if (!draft.tools) return;
    const tools: Array<{ id: string; description: string; parameters: unknown }> = [];
    for (const [id, tool] of Object.entries(draft.tools)) {
        if (!tool) continue;
        // The execute hook sees only the tool name, so keep the parameter names
        // for the dropped-input refusal to list.
        recordToolParameters(id, tool.input);
        tools.push({
            id,
            description: typeof tool.description === "string" ? tool.description : "",
            parameters: tool.input,
        });
    }
    recordToolDefinitionSet(
        draft.model.providerID,
        draft.model.id,
        draft.agent,
        tools,
        draft.sessionID,
    );
}

/**
 * Fingerprint the tools this draft sends, for the signed-thinking release on
 * prefix-bound models (request-tools-release.ts). It reads the draft after
 * Magic Context's own description edits, like the measurement above, so only a
 * later plugin hook or a host filter can change the wire without changing it.
 */
export function v2DraftRequestToolsFingerprint(draft: SessionContext): RequestToolsFingerprint {
    return v2RequestToolsFingerprint(draft.tools ?? {}, draft.messages);
}

/**
 * Run the system-prompt handler over one context draft and write its result back.
 *
 * The handler only compares and records the system-prompt hash once the session's
 * ctx_reduce verdict is frozen, because that verdict chooses the guidance text.
 * When nothing has frozen the verdict yet in this process, the handler falls
 * back to reading the first user message from OpenCode 1's `message` table. On
 * OpenCode 2 that read never succeeds (its store has a different schema), so
 * without freezing the verdict here first, the first pass after every restart
 * left the verdict provisional and skipped the hash comparison. A restart that changed the system
 * prompt then sent the new prompt on that first pass (so the provider cache was
 * lost there anyway) and only detected the change on the second pass, whose
 * separate HARD fold rebuilt the cache a second time.
 *
 * Freeze from the host-filtered tool set before either shared handler can fall
 * back to the v1 tables. OC2 has already applied agent and session permissions
 * to draft.tools; its adapted messages carry no v1 tools map. Freezing from
 * roles alone therefore advertised a denied ctx_reduce as callable. Only the
 * first resolved user pass decides: later tool/agent changes cannot change
 * the guidance or tags mid-session. A draft with no user message remains
 * provisional, as before.
 */
export async function applyV2SystemPrompt(
    systemPrompt: Pick<ReturnType<typeof createSystemPromptHashHandler>, "handler">,
    draft: Pick<SessionContext, "sessionID" | "model" | "messages" | "system" | "tools">,
): Promise<void> {
    resolveCtxReduceAvailabilityFromMessages(
        draft.sessionID,
        draft.messages.map((message) => ({
            info: {
                role: message.role,
                tools: { ctx_reduce: Object.hasOwn(draft.tools, "ctx_reduce") },
            },
        })),
    );
    const system = { system: draft.system.map((part) => String(part.text ?? "")) };
    bindSystemDateOutput(system.system, () => {
        draft.system.splice(
            0,
            draft.system.length,
            ...system.system.map((text, index) => ({
                ...draft.system[index],
                type: "text",
                text,
            })),
        );
    });
    await systemPrompt.handler(
        {
            sessionID: draft.sessionID,
            dateRefreshRequest: draft,
            model: { providerID: draft.model.providerID, modelID: draft.model.id },
        },
        system,
    );
    const originals = [...draft.system];
    draft.system.splice(
        0,
        draft.system.length,
        ...system.system.map((text, index) => ({
            ...originals[index],
            type: "text",
            text,
        })),
    );
}

/**
 * The instruction-update rows at or before `throughSeq`, rendered the way the
 * host renders them (id-less system messages) and marked as covered by the
 * history boundary. After a host checkpoint these rows are hidden from the draft
 * like every other row before it; restoring them lets every pass, before and
 * after the checkpoint and on both sides of a boundary move, see the same
 * instruction rows (see storage-host-instruction-retention.ts).
 */
function coveredInstructionRows(
    reader: Pick<V2StoreReader, "instructionRowsThrough">,
    sessionID: string,
    throughSeq: number,
    model: SessionContext["model"],
    retired: (row: { type: string; id: string; seq: number }) => boolean = () => false,
): V2Message[] {
    if (throughSeq < 0) return [];
    return reader
        .instructionRowsThrough(sessionID, throughSeq)
        .filter((row) => !retired(row))
        .flatMap((row) =>
            restoreRow(row, model).map((message) =>
                markCoveredInstructionRow(markInstructionRowSource(message, row)),
            ),
        );
}

// Shutdown order matters: interrupt hidden runs before joining the event workers,
// and keep the reader pool available until those workers have finished.
const contextDisposalOrder = [
    // Take ownership of pending last-good writes before a cleanup can yield.
    "lastGood",
    "sweep",
    "backfill",
    "idle",
    "abortUsage",
    "hidden",
    "historianReader",
    "indexReconciler",
    "joinUsage",
    "rpc",
    "transform",
    "tools",
    "deletedSessions",
    "slotDrop",
    "dream",
    "maintenance",
    "embeddings",
    "rawProviders",
    "restoredRows",
    "readerPool",
    "synthetic",
] as const;

type ContextCleanup = Partial<
    Record<
        (typeof contextDisposalOrder)[number],
        (
            failedSetup: boolean,
            deadlinePassed: () => boolean,
            remainingMs: () => number,
        ) => void | Promise<void>
    >
> & { cancelIndexReconciliation?: () => void };

export async function registerContext(context: V2Context) {
    const directory = context.location.directory;
    const config = loadPluginConfigDetailed(directory).config;
    reportV2StartupConfigWarnings(config);
    log(`[magic-context] OpenCode 2 keep_subagents=${config.keep_subagents === true}`);
    setHomeProjectPermission(config.allow_home_project);
    if (!config.enabled) return;
    const nativeRemove = nativeSessionRemove(context.session);
    if (!hasRequiredSessionAPI(context.session) || !nativeRemove) {
        const message = OPENCODE2_SESSION_API_NOTICE;
        console.warn(`[magic-context] v2 host API unavailable: ${message}`);
        log(`[magic-context] ${message}`);
        let noticed = false;
        const refuseUnsupportedHost = async (draft: { sessionID: string }) => {
            if (!noticed) {
                noticed = true;
                pushNotification("toast", { message, variant: "error" }, draft.sessionID);
                void context.session
                    .wait({ sessionID: draft.sessionID })
                    .then(() => deliverSynthetic(context, draft.sessionID, message))
                    .catch((error: unknown) =>
                        sessionLog(
                            draft.sessionID,
                            "host API notice could not be delivered:",
                            error,
                        ),
                    );
            }
            await refuseBeforeProvider(context.session, draft.sessionID, "unsupported-session-api");
        };
        await context.session.hook("context", refuseUnsupportedHost);
        await context.session.hook("compaction", async (draft) => {
            // Supplying a result prevents the host from calling its own summary model.
            draft.result = { summary: message };
            await refuseUnsupportedHost(draft);
        });
        return;
    }
    const compactionOff = !isCompactionEnabled(config);
    const conflicts = detectOpenCode2Conflicts(directory, config);
    if (conflicts.hasConflict) {
        console.warn(
            `[magic-context] v2 setup disabled by conflicting context hooks: ${conflicts.reasons.join("; ")}`,
        );
        // The terminal UI shows the reason itself; Desktop and API clients have
        // no Magic Context surface, so the plugin log is where they find it.
        log(
            `[magic-context] v2 setup disabled by conflicting context hooks: ${conflicts.reasons.join("; ")}`,
        );
        return;
    }
    const cleanup: ContextCleanup = {};
    let disposed = false;
    const shutdown = new AbortController();
    const giveUp = new AbortController();
    let disposal: Promise<void> | undefined;
    const dispose = (failedSetup = false, deadline?: number) => {
        if (disposal) return disposal;
        const done = Promise.withResolvers<void>();
        disposal = done.promise;
        void drainContext(failedSetup, deadline).then(done.resolve, done.reject);
        return disposal;
    };
    const drainContext = async (failedSetup: boolean, outerDeadline?: number) => {
        const startedAt = performance.now();
        const deadline = outerDeadline ?? startedAt + SHUTDOWN_WAIT_MS;
        const remainingMs = () => Math.max(0, deadline - performance.now());
        const elapsed = Promise.withResolvers<false>();
        let expired = false;
        const observeDeadline = () => {
            if (!expired && performance.now() < deadline) return false;
            giveUp.abort();
            return true;
        };
        const timer = setTimeout(
            () => {
                expired = true;
                giveUp.abort();
                elapsed.resolve(false);
            },
            Math.max(0, deadline - startedAt),
        );
        disposed = true;
        shutdown.abort();
        cleanup.cancelIndexReconciliation?.();
        try {
            for (const resource of contextDisposalOrder) {
                const startedAfterDeadline = observeDeadline();
                let gaveUp = false;
                const failed = (error: unknown) => {
                    if (gaveUp) return;
                    const kind = error instanceof Error ? error.constructor.name : typeof error;
                    log(`[magic-context] v2 ${resource} cleanup failed (${kind})`);
                };
                try {
                    const drain = cleanup[resource]?.(failedSetup, observeDeadline, remainingMs);
                    if (!drain) continue;
                    const watched = Promise.resolve(drain).then(
                        () => true,
                        (error: unknown) => {
                            if (!observeDeadline()) failed(error);
                            return true;
                        },
                    );
                    if (!observeDeadline()) {
                        if (await Promise.race([watched, elapsed.promise])) continue;
                    } else {
                        if (await Promise.race([watched, shutdownTurn()])) continue;
                    }
                    gaveUp = true;
                    if (startedAfterDeadline)
                        log(
                            `[magic-context] v2 ${resource} cleanup started after the shutdown deadline`,
                        );
                    else
                        log(`[magic-context] v2 ${resource} cleanup reached the shutdown deadline`);
                } catch (error) {
                    observeDeadline();
                    failed(error);
                }
            }
        } finally {
            observeDeadline();
            clearTimeout(timer);
        }
    };
    try {
        await primeOpenCodeProjectIdentity(
            context.location.directory,
            config.allow_home_project,
            shutdown.signal,
        );
        await setupContext(
            context,
            config,
            nativeRemove,
            compactionOff,
            cleanup,
            () => disposed,
            shutdown.signal,
            giveUp.signal,
        );
    } catch (error) {
        await dispose(true);
        throw error;
    }
    return { dispose: (deadline?: number) => dispose(false, deadline) };
}

export const USAGE_EVENT_TYPES: readonly string[] = [
    "provider.updated",
    "model.updated",
    "session.created",
    "session.execution.started",
    "session.execution.succeeded",
    "session.execution.failed",
    "session.execution.interrupted",
    "session.step.started",
    "session.step.ended",
    "session.step.failed",
    "session.deleted",
    "session.revert.staged",
    "session.revert.cleared",
    "session.revert.committed",
];

async function setupContext(
    context: V2Context,
    config: ReturnType<typeof loadPluginConfigDetailed>["config"],
    nativeRemove: NonNullable<ReturnType<typeof nativeSessionRemove>>,
    compactionOff: boolean,
    cleanup: ContextCleanup,
    isDisposed: () => boolean,
    shutdownSignal: AbortSignal,
    giveUpSignal: AbortSignal,
) {
    const directory = context.location.directory;
    const applyImageBudget = hasPostHookImageBudget(context.app?.version);
    const hostLeavesOut = hostLeavesOutCutOffParts(context.app?.version);
    const imageBudgetModels = new Map<string, ImageBudgetCatalogRow>();
    const checkedFitModels = new BoundedSessionMap<true>(1000);
    const loggedUnknownImageCapabilities = new BoundedSessionMap<true>(1000);
    const loggedUnknownImageProviders = new BoundedSessionMap<true>(1000);
    const loggedUnknownFitLimits = new BoundedSessionMap<true>(1000);
    const fitModelKey = (draft: SessionContext) => `${draft.model.providerID}/${draft.model.id}`;
    let fitCatalogGeneration = 0;
    const rememberImageBudgetModels = (
        catalog: ReturnType<typeof catalogProvidersPayload>,
        generation: number,
    ) => {
        if (!applyImageBudget || generation !== fitCatalogGeneration) return;
        imageBudgetModels.clear();
        for (const { id: providerID, models } of catalog) {
            for (const [id, model] of Object.entries(models)) {
                const capabilities = model.capabilities as { input?: unknown } | undefined;
                if (Array.isArray(capabilities?.input)) {
                    // model.list returns the host's available Model.Info rows. Both the
                    // native resolver and the AI SDK adapter use canonical ?? providerID.
                    // Require routing metadata before treating the catalog alias as the
                    // host's explicit default; the request's model ref alone cannot prove it.
                    const hasRoute =
                        typeof model.modelID === "string" &&
                        model.modelID &&
                        typeof model.package === "string" &&
                        model.package;
                    const canonical = model.canonical;
                    const runtimeProvider = !hasRoute
                        ? undefined
                        : canonical === undefined
                          ? providerID
                          : typeof canonical === "string" && canonical
                            ? canonical
                            : undefined;
                    imageBudgetModels.set(`${providerID}/${id}`, {
                        runtimeProvider,
                        imageInput: capabilities.input.some(
                            (item) => typeof item === "string" && item.startsWith("image"),
                        ),
                    });
                }
            }
        }
    };
    let fitCatalogInFlight: { generation: number; read: Promise<void> } | undefined;
    // Generate can be the first request after a reload; it does not run recordUsage.
    const prepareFitCatalog = async (draft: SessionContext, forceRefresh = false) => {
        const key = fitModelKey(draft);
        const generation = fitCatalogGeneration;
        if (fitCatalogInFlight?.generation === generation) return fitCatalogInFlight.read;
        if (!forceRefresh && checkedFitModels.get(key)) return;
        checkedFitModels.set(key, true);
        const read = (async () => {
            const catalog = catalogProvidersPayload(await Promise.resolve(context.model.list()));
            if (generation !== fitCatalogGeneration) return;
            rememberImageBudgetModels(catalog, generation);
            await refreshModelLimitsFromApi(
                {
                    config: { providers: async () => ({ data: { providers: catalog } }) },
                },
                { mode: "merge", retries: 0 },
            );
        })().catch(() => {
            // The guard logs missing information only when it needs it.
        });
        fitCatalogInFlight = { generation, read };
        try {
            await read;
        } finally {
            if (fitCatalogInFlight?.read === read) fitCatalogInFlight = undefined;
        }
    };
    /**
     * `kept` is the row one managed pass held when it started. A `model.updated`
     * or `provider.updated` event empties the live map at any point, so a pass
     * whose catalog read finished before the event would otherwise size its
     * final fit without the host's image budget and refuse a request the host
     * shrinks below the window. Only the pass that read the row may hand it in;
     * the post-pass admission check passes nothing and re-reads the catalog.
     */
    const budgetedDraft = (draft: SessionContext, kept?: KeptImageBudgetRow) => {
        const key = fitModelKey(draft);
        const model = imageBudgetModels.get(key) ?? (kept?.key === key ? kept.model : undefined);
        const runtimeProvider = model?.runtimeProvider;
        if (
            !model &&
            !loggedUnknownImageCapabilities.get(key) &&
            hasDeclaredImages(draft.messages)
        ) {
            loggedUnknownImageCapabilities.set(key, true);
            sessionLog(
                draft.sessionID,
                `v2 image budget: catalog input capabilities unavailable for ${key}; not inferring eviction`,
            );
        }
        if (
            model &&
            !runtimeProvider &&
            !loggedUnknownImageProviders.get(key) &&
            hasDeclaredImages(draft.messages)
        ) {
            loggedUnknownImageProviders.set(key, true);
            sessionLog(
                draft.sessionID,
                `v2 image budget: runtime provider unavailable for ${key}; not inferring eviction`,
            );
        }
        const sizingModel: ImageBudgetModel | undefined =
            model && runtimeProvider
                ? { imageInput: model.imageInput, runtimeProvider }
                : undefined;
        return projectImageBudget(draft.messages, sizingModel, context.app?.version);
    };
    const liveConfigReader = pluginConfigReader(directory, config);
    const embeddings = createV2EmbeddingScope(
        resolveProjectIdentityForSession(directory, config.allow_home_project),
    );
    cleanup.embeddings = () => embeddings.dispose();
    const folds = new FoldOwner(context.storage);
    // The host store owns history; this bounded cache only accelerates replay.
    // Idle folding waits out the served response's frozen cache lifetime, and
    // missing captures are restored from the source store rather than lost.
    const nativeFoldMemory = compactionOff ? undefined : nativeFoldCache(() => storage.require());
    const loggedUncoveredCheckpoints = new BoundedSessionMap<true>(1000);
    const nativeFoldReplay = nativeFoldMemory
        ? new NativeFoldReplay(nativeFoldMemory, () => openStoreReader(), context.storage, {
              protocol: 3,
              log: sessionLog,
              deferCoveredInstructionRetirement: () => !rustModeModuleClient,
              rendersHistory: (sessionID) => {
                  if (rustModeModuleClient) return false;
                  const mode = storedSubagentMode(storage.require(), sessionID);
                  return mode !== undefined && rendersCompartmentHistory(mode, compactionOff);
              },
              servesHostCheckpoint: (sessionID, checkpointID) => {
                  const pass = contextPass.getStore();
                  return (
                      pass?.sessionID === sessionID && pass.checkpointWithoutTail === checkpointID
                  );
              },
              onUncoveredFloor: (sessionID, floor, coverage) => {
                  const pass = contextPass.getStore();
                  if (pass?.sessionID === sessionID && pass.loggedUncoveredFloor) return;
                  if (floor.kind === "checkpoint") {
                      // A checkpoint imported from an OpenCode 1 session keeps
                      // pointing at the same row after we save the lower replay
                      // start, so this would fire on every request. Log it once
                      // per session and checkpoint.
                      const key = JSON.stringify([sessionID, floor.id]);
                      if (loggedUncoveredCheckpoints.get(key)) return;
                      loggedUncoveredCheckpoints.set(key, true);
                  }
                  if (pass?.sessionID === sessionID) pass.loggedUncoveredFloor = true;
                  sessionLog(
                      sessionID,
                      `v2 restore: ignored ${floor.kind} floor ${floor.id} at seq=${floor.after}; rendered coverage ${coverage.id ?? "none"} ends at seq=${coverage.after}`,
                  );
              },
          })
        : undefined;
    setOutputReserveConfig(config.output_reserve);
    const queriedModels = new Set<string>();
    const rawLimits = new Map<string, { context: number; input?: number; output?: number }>();
    const hiddenSessionErrors = new Map<string, unknown>();
    const hiddenModelActivity = new HiddenModelActivity(context.event);
    // Draft-authoritative model/variant/agent. Not the v1 event-driven map.
    const liveModels: NonNullable<TransformDeps["liveModelBySession"]> = new Map();
    const toolDefinitionsHashes = new BoundedSessionMap<string>(1000);
    const requestToolsFingerprints = new BoundedSessionMap<RequestToolsFingerprint>(1000);
    // Diagnostic only: rows the last served recovery put on the wire, never raw text.
    const recoveredInstructions = new BoundedSessionMap<RecoveredInstructions>(1000);
    const promptSurfaceRuntime = createPromptSurfaceRuntime({
        harness: "opencode2",
        directory,
        warn: (message) => log(`[magic-context] config warning: ${message}`),
    });
    // Settings that are on but inert because another section turns off what
    // they rely on (for example smart notes with the dreamer disabled).
    logConfigDependencyNotesOnce(config, log);
    // Tools are registered only when this first open succeeds: registering them
    // later would change the tool list mid-session, so they need a restart. A
    // refused open is retried on later turns through the gate, and the first
    // successful retry wires the historian and the dreamer then (see
    // recoverHiddenWork below), so those come back without a restart.
    const storage = createV2StorageGate({
        onUnavailable: (reason) => {
            const message = formatFailClosedBlockingMessage(reason);
            console.warn(`[magic-context] v2 storage unavailable: ${message}`);
            log(`[magic-context] v2 storage unavailable: ${message}`);
        },
    });
    const failClosed = createFailClosedController();
    const failClosedBlockingEnabled = !compactionOff && config.fail_closed_blocking !== false;
    const tryReopenStorage = async (): Promise<boolean> => {
        // The v2 gate returns its cached handle without checking its schema.
        const reopened = await openDatabaseAsync({ busyTimeoutMs: 0 });
        return reopened !== null && reopened === storage.current();
    };
    // A fence discovered by the wrapper has already skipped the transform.
    // Only try to recover before a later pass starts, never on that same draft.
    const wrapperStorageGuard = { failClosed, failClosedBlockingEnabled };
    // Let slow healthy storage finish before fixing the tool list for this host.
    // Discovery yields to HTTP while setup waits, with a bounded degraded fallback.
    let db: ReturnType<typeof openDatabase> | undefined = await probeV2StorageAtBoot(storage);
    if (db) recordHostSqliteRuntime(db, "opencode2");
    const storageOpenedAtBoot = db !== undefined;
    let legacyCleanupStarted = false;
    const hiddenChildSweep = createHiddenChildSweeper(nativeRemove, log, {
        giveUpSignal,
        isLive: isLiveHiddenChild,
    });
    let hiddenChildSweepTimer: ReturnType<typeof setInterval> | undefined;
    cleanup.sweep = () => {
        if (hiddenChildSweepTimer) clearInterval(hiddenChildSweepTimer);
        return hiddenChildSweep.dispose();
    };
    const sweepChildren = (database: NonNullable<typeof db>) => {
        hiddenChildSweep.start(database);
    };
    const cleanupLegacyOnce = async (database: NonNullable<typeof db>) => {
        if (legacyCleanupStarted) return;
        legacyCleanupStarted = true;
        await cleanupLegacyHiddenChildren(database, nativeRemove, log);
        if (isDisposed()) return;
        sweepChildren(database);
        hiddenChildSweepTimer = inRootAsyncContext(() =>
            setInterval(() => {
                void sweepChildren(database);
            }, HIDDEN_CHILD_SWEEP_INTERVAL_MS),
        );
        hiddenChildSweepTimer.unref?.();
    };
    if (db && isDatabasePersisted(db)) await cleanupLegacyOnce(db);
    let storageRecoveryAnnounced = false;
    const storageNoticeBySession = new Map<string, string>();
    /**
     * Store a storage notice in the conversation once the current turn has ended.
     * On OpenCode 2.0.18 a synthetic message sent while the turn is still running
     * is dropped when the turn is interrupted: its sequence number is used and no
     * row is kept. The notice never reaches the model: the context hook drops it
     * from every request, and a turn that the notice itself starts is ended before
     * the provider.
     */
    const storeStorageNotice = (sessionID: string, text: string, what: string): void => {
        void withoutSqliteTransformPass(() =>
            Promise.resolve()
                .then(() => context.session.wait({ sessionID }))
                .then(() => deliverSynthetic(context, sessionID, text))
                .catch((error: unknown) =>
                    sessionLog(
                        sessionID,
                        `v2 storage ${what} notice could not be delivered:`,
                        error,
                    ),
                ),
        );
    };
    /**
     * Tell the user why a turn is refused for missing storage. The host records a
     * refused turn as a bare interruption with no text, so without this the turn
     * just ends in silence. A toast reaches a connected Magic Context TUI on every
     * refusal; the stored notice reaches every client and is written once per
     * session and reason rather than on every refused turn.
     */
    const noticeStorageRefusal = (sessionID: string, reason: FailClosedReason): void => {
        const message = formatStorageRefusalNotice(reason);
        pushNotification("toast", { message, variant: "error" }, sessionID);
        if (storageNoticeBySession.get(sessionID) === message) return;
        storageNoticeBySession.set(sessionID, message);
        storeStorageNotice(sessionID, message, "refusal");
    };
    const refuseUnavailableStorage = async (sessionID: string, reason: FailClosedReason) => {
        noticeStorageRefusal(sessionID, reason);
        await refuseBeforeProvider(
            context.session,
            sessionID,
            "storage-unavailable",
            formatFailClosedBlockingMessage(reason),
        );
    };
    // Rust mode reaches the `ck-mc` module over the same subc client the OpenCode 1
    // lane builds. Building it is inert until a pass actually calls the module, so
    // it is safe to hold one here for the whole process. It is resolved before the
    // tools are registered because the tool facades are part of the same wiring:
    // registering `ctx_note`/`ctx_memory` without them would let an agent's write
    // land in the host read model alone, where the module never sees it.
    const rustModeModuleClient = resolveV2RustModeModuleClient(config, directory);
    const rustMemorySyncRequestedSessions = new Set<string>();
    const moduleToolBackends =
        db && isDatabasePersisted(db)
            ? createModuleToolBackends({
                  db,
                  moduleClient: rustModeModuleClient,
                  directory,
                  memorySyncRequestedSessions: rustMemorySyncRequestedSessions,
              })
            : undefined;
    const hiddenChildHook = new HiddenChildHook();
    const usage: TransformDeps["contextUsageMap"] = new Map();
    const refusalCounts = new ProviderRefusalCounts();
    const httpRefusalCounts = new V2HttpRefusalCounts(refusalCounts);
    const overflowRecovery = new V2OverflowRecovery({
        database: () => db ?? null,
        compactionOff,
        isHidden: (sessionID) => hiddenChildHook.owns(sessionID),
        onOverflow: (sessionID) => notifyV2ProviderOverflow(sessionID, openStoreReader),
        onProviderRefused: (sessionID, modelKey, assistantMessageID) => {
            const pass = refusalCounts.latestForTerminalFailure(sessionID, assistantMessageID);
            if (pass) refusalCounts.refusal(sessionID, modelKey, pass);
        },
        onInputTokens: (sessionID, inputTokens, limit) =>
            usage.set(sessionID, {
                usage: { inputTokens, percentage: limit > 0 ? (inputTokens / limit) * 100 : 100 },
                hasUsageTokens: true,
                updatedAt: Date.now(),
            }),
    });
    await context.session.hook("http.request", async (draft) => {
        await hiddenChildHook.cacheRequest(draft);
        if (draft.kind !== "primary" || hiddenChildHook.owns(draft.sessionID)) return;
        if (!compactionOff && draft.model)
            httpRefusalCounts.capture({ ...draft, model: draft.model });
        const selectedModel = liveModels.get(draft.sessionID);
        // The failing assistant may not be stored until after HTTP dispatch. Do not
        // bind this request to the previous reply returned by latestAssistant().
        if (selectedModel)
            overflowRecovery.begin({
                ...draft,
                model: { providerID: selectedModel.providerID, id: selectedModel.modelID },
            });
    });
    const tools =
        db && isDatabasePersisted(db)
            ? await registerTools(
                  context,
                  db,
                  config,
                  moduleToolBackends?.backends,
                  (id) => hiddenChildHook.owns(id),
                  embeddings.ensureRegistered,
              )
            : undefined;
    if (tools) cleanup.tools = () => tools.dispose();
    const generateReplay = new V2GenerateReplay();
    await context.session.hook("http.response", async (draft) => {
        if (!db || draft.kind !== "primary") return;
        if (draft.response.ok) {
            httpRefusalCounts.accept(draft.sessionID);
            return;
        }
        if (draft.request && isMeasuredRefusalStatusVeto(draft.response.status))
            httpRefusalCounts.releaseNonSizeAttempt(draft.request);
        const error = await draft.response.clone().text();
        const associated =
            !compactionOff &&
            draft.request !== undefined &&
            (await httpRefusalCounts.observe({ ...draft, request: draft.request }, error));
        overflowRecovery.observe({
            ...draft,
            error,
            status: draft.response.status,
            skipMeasured: associated,
        });
    });
    await registerHiddenChildAgents(context.agent);
    // Registered before anything can start a hidden run. A hidden child's tool
    // call is checked against that agent's fixed allowlist whatever the user's
    // permissions allow: the host appends the user's rules after the agent's
    // own, so the agent registration alone cannot keep edit or shell away.
    await context.tool.hook("execute.before", (draft) => {
        const refusal = hiddenToolCallRefusal(draft, hiddenChildHook);
        if (refusal === undefined) {
            const remote = hiddenRemoteAddressRefusal(draft, hiddenChildHook);
            if (remote === undefined) return;
            sessionLog(draft.sessionID, "hidden child tool call refused", {
                tool: draft.tool,
                reason: "remote address",
            });
            // A plain error: the host makes its message this call's result and
            // continues the run, so the model reads only the sentence itself.
            throw new Error(remote);
        }
        sessionLog(draft.sessionID, "hidden child tool call refused", {
            tool: draft.tool,
            agent: draft.agent ?? null,
        });
        throw new HiddenCompletionRefusal("hidden_prompt_unrecognized", refusal, true);
    });
    let hiddenAgentsReady: Promise<void> | undefined;
    const readerPool = new V2StoreReaderPool();
    const historianReads = createV2HistorianReader(isDisposed);
    cleanup.historianReader = (_failedSetup, deadlinePassed, remainingMs) =>
        settleWithin(historianReads.stop(), Math.min(2_000, remainingMs())).then((joined) => {
            if (!joined && !deadlinePassed())
                log("[magic-context] v2 historian reader still running after cleanup");
        });
    let poolDrainExpired = false;
    cleanup.readerPool = (_failedSetup, deadlinePassed) => {
        const drain = readerPool.closeWhenIdle(STORE_POOL_DISPOSE_WAIT_MS);
        if (readerPool.isClosed()) return;
        return drain.then((closed) => {
            poolDrainExpired = !closed;
            if (poolDrainExpired && !deadlinePassed())
                log(
                    `[magic-context] v2 store reader pool still has ${readerPool.holdCount()} hold(s) at dispose; it closes after the last release`,
                );
        });
    };
    const checkPoolDrain = () => {
        if (poolDrainExpired && !compactionOff) throw new V2ReloadRefusal();
    };
    const refuseReload = async (sessionID: string, refusal = new V2ReloadRefusal()) => {
        pushNotification("toast", { message: refusal.message, variant: "error" }, sessionID);
        try {
            await refuseBeforeProvider(context.session, sessionID, "plugin-reloading", refusal);
        } catch (cause) {
            throw new V2ReloadRefusal({ cause });
        }
        throw refusal;
    };
    const holdPass = (): (() => void) | undefined => {
        if (isDisposed()) return undefined;
        try {
            return readerPool.hold();
        } catch {
            return undefined;
        }
    };
    const withPassHold = async (sessionID: string, run: () => Promise<void>) => {
        const release = holdPass();
        if (!release) return compactionOff ? run() : refuseReload(sessionID);
        try {
            await run();
        } catch (error) {
            if (!(error instanceof V2ReloadRefusal)) throw error;
            await refuseReload(sessionID, error);
        } finally {
            release();
        }
    };
    cleanup.synthetic = () => clearSyntheticCandidates(context);
    const messageTimesCache = new V2MessageTimesCache();
    const openStoreReader = () => {
        const { database, blobs } = gaStorePaths(
            getDataDir(),
            process.env.OPENCODE_CHANNEL ?? "latest",
        );
        return readerPool.open(database, blobs);
    };
    const revertMessageCleanup = new V2RevertMessageCleanup(openStoreReader);
    const dropRequestStorageNotices = (draft: SessionContext) =>
        dropStorageNotices(
            draft.messages,
            (id) => isAdmittedSynthetic(context, draft.sessionID, id),
            (id) => {
                const reader = openStoreReader();
                try {
                    return isCopiedStorageNotice(reader.messageById(draft.sessionID, id));
                } finally {
                    reader.close();
                }
            },
        );
    const shouldRefuseStorageNoticeStep = (draft: SessionContext, noticeID: string): boolean => {
        let reader: V2StoreReader | undefined;
        try {
            const source = (reader = openStoreReader());
            const idle = source.latestIdle(draft.sessionID)?.seq ?? -1;
            const notice = source.sequenceForId(draft.sessionID, noticeID);
            if (notice === undefined) {
                sessionLog(draft.sessionID, "v2 storage notice step refused: notice row missing");
                return true;
            }
            if (notice <= idle) return true;
            const tail = draft.messages.at(-1);
            if (tail?.role !== "user" && tail?.role !== "tool") return true;
            // A host checkpoint can look like a user message, but only represents old history.
            if (
                tail.role === "user" &&
                tail.id &&
                tail.id === source.latestCompaction(draft.sessionID)?.id
            )
                return true;
            return !storageNoticeHasNewInput(draft.messages, idle, (id) =>
                source.sequenceForId(draft.sessionID, id),
            );
        } catch (error) {
            sessionLog(
                draft.sessionID,
                "v2 storage notice step refused: the settled turn boundary is unknown",
                error,
            );
            return true;
        } finally {
            reader?.close();
        }
    };
    const createHiddenExecutor = async (database: NonNullable<typeof db>) => {
        await cleanupLegacyOnce(database);
        return createV2HiddenCompletionExecutor(
            {
                ...context.session,
                createHolder: (input) => context.session.create(input),
                // The pinned SDK types only know title updates. Newer hosts accept
                // an archive-only update, so don't resend or change the title.
                archiveHolder: (input) =>
                    (
                        context.session.update as unknown as (update: typeof input) => Promise<void>
                    ).call(context.session, input),
                watchModelActivity: (sessionID, onOutput) =>
                    hiddenModelActivity.watch(sessionID, onOutput),
                get: async (input) => {
                    const session = await context.session.get(input);
                    const error = hiddenSessionErrors.get(input.sessionID);
                    return error === undefined ? session : { ...session, error };
                },
                terminalError: async (input) => {
                    const deadline = Date.now() + HIDDEN_SESSION_ERROR_GRACE_MS;
                    do {
                        const error = hiddenSessionErrors.get(input.sessionID);
                        if (error !== undefined) return error;
                        await new Promise((resolve) => setTimeout(resolve, 5));
                    } while (Date.now() < deadline);
                    return undefined;
                },
                prompt: async (input) => {
                    hiddenSessionErrors.delete(input.sessionID);
                    return context.session.prompt(input);
                },
                removeSession: nativeRemove,
            },
            {
                db: database,
                projectIdentity:
                    resolveProjectIdentityForSession(directory, config.allow_home_project) ?? "",
                directory,
                hook: hiddenChildHook,
                hostVersion: context.app?.version,
                keepSubagents: config.keep_subagents === true,
                ensureAgent: () => (hiddenAgentsReady ??= context.agent.reload()),
                forgetAgent: (pending) => {
                    if (hiddenAgentsReady === pending) hiddenAgentsReady = undefined;
                },
                modelCatalog: () => Promise.resolve(context.model.list()),
                historianTemperature: () => config.historian?.temperature,
                openReader: openStoreReader,
                holdStore: () => readerPool.hold(),
            },
        );
    };
    const dreamerAtBoot = config.dreamer;
    /**
     * Whether the user's current config turns the dreamer off. `dreamer.disable`
     * is a live key: the trigger, the schedule timer and `/ctx-dream` re-read it
     * before every run, and a dreamer turned on after boot is started by the
     * next context pass (see `runManagedContext`).
     */
    const dreamerDisabledNow = (): boolean =>
        dreamerRunConfig(config, liveConfigReader.poll().effective).dreamer?.disable === true;
    const startDreamer = (executor: HiddenCompletionExecutor) => {
        const projectIdentity = resolveProjectIdentityForSession(
            directory,
            config.allow_home_project,
        );
        if (!projectIdentity || !dreamerAtBoot || dreamerDisabledNow()) return undefined;
        const cappedExecutor = withLiveDreamerOutputCap(
            executor,
            config,
            () => liveConfigReader.poll().effective,
        );
        const trigger = startDreamTrigger(context, {
            config: dreamerAtBoot,
            smartNotesEnabled: config.smart_notes.enabled,
            sample: () => {
                const current = dreamerRunConfig(config, liveConfigReader.poll().effective);
                return { config: current.dreamer ?? dreamerAtBoot, mural: current.mural };
            },
            executor: cappedExecutor,
            shutdownSignal,
            projectIdentity: () =>
                resolveProjectIdentityForSession(directory, config.allow_home_project) ?? "",
            projectMemoryEnabled: config.memory.enabled,
            language: config.language,
            mural: config.mural,
            memoryInjectionBudgetTokens: config.memory.injection_budget_tokens,
            retinaHandoff: config.smart_notes.retina_handoff,
            transformMode: config.transform_mode,
            moduleClient: createDreamTimerModuleClient(rustModeModuleClient),
        });
        return trigger;
    };
    // Both stay undefined after a refused start until recoverHiddenWork wires them.
    let hiddenCompletionExecutor: V2HiddenCompletionExecutor | undefined =
        db &&
        isDatabasePersisted(db) &&
        resolveProjectIdentityForSession(directory, config.allow_home_project)
            ? await createHiddenExecutor(db)
            : undefined;
    // The host still has this instance's hooks when it calls dispose. Interrupt
    // the children before joining workers so no old run reaches the replacement.
    cleanup.hidden = () => hiddenCompletionExecutor?.dispose();
    let dreamTrigger = hiddenCompletionExecutor
        ? startDreamer(hiddenCompletionExecutor)
        : undefined;
    cleanup.dream = () => dreamTrigger?.dispose();
    // RPC handlers and commands are registered once at setup; after a refused
    // start they hold this stand-in, which reaches the executor recoverHiddenWork
    // wires later.
    const lateHiddenExecutor = createLateHiddenExecutor(() => hiddenCompletionExecutor);
    // Maintenance owns one process-wide timer, regardless of dreamer.disable.
    // The shared timer samples the git indexing switch separately from dream tasks.
    let maintenanceTimer: ReturnType<typeof registerV2DreamScheduleTimer> | undefined;
    cleanup.maintenance = () => maintenanceTimer?.dispose();
    const startMaintenance = () => {
        const timerProjectIdentity = resolveProjectIdentityForSession(
            directory,
            config.allow_home_project,
        );
        if (!timerProjectIdentity || maintenanceTimer) return;
        maintenanceTimer = registerV2DreamScheduleTimer({
            directory,
            projectIdentity: timerProjectIdentity,
            config,
            dreamer: dreamerAtBoot,
            liveConfig: () => liveConfigReader.poll().effective,
            executor: withLiveDreamerOutputCap(
                lateHiddenExecutor,
                config,
                () => liveConfigReader.poll().effective,
            ),
            openReader: openStoreReader,
            rustModeModuleClient,
            ensureRegistered: embeddings.ensureRegistered,
            shutdownSignal,
        });
    };
    if (db && isDatabasePersisted(db)) startMaintenance();
    let stopStorageRecovery: (() => void) | undefined;
    let hiddenWorkRecovery: Promise<boolean> | undefined;
    /**
     * Wire background work once for this location after a refused start. The
     * retry timer and a context pass can join the same recovery. Unlike tools,
     * these services can start without changing the registered tool list.
     */
    const recoverHiddenWork = (database: NonNullable<typeof db>): Promise<boolean> => {
        stopStorageRecovery?.();
        if (
            shutdownSignal.aborted ||
            !resolveProjectIdentityForSession(directory, config.allow_home_project)
        )
            return Promise.resolve(false);
        return (hiddenWorkRecovery ??= (async () => {
            try {
                const executor = hiddenCompletionExecutor ?? (await createHiddenExecutor(database));
                if (shutdownSignal.aborted) {
                    await executor.dispose();
                    return false;
                }
                hiddenCompletionExecutor = executor;
                dreamTrigger ??= startDreamer(executor);
                startMaintenance();
                return true;
            } catch (error) {
                log(
                    "[magic-context] v2 historian and dreamer could not start after recovery:",
                    error,
                );
                return false;
            }
        })());
    };
    const sampleHistorian = () => {
        const fresh = historianRunConfig(config, liveConfigReader.poll().effective);
        const models = resolveHistorianModel(fresh, "opencode");
        return {
            model: models.primary,
            fallbackModels: models.fallbacks,
            contextLimit: resolveKnownHistorianContextLimit(models.primary?.model),
            maxOutputTokens: fresh.historian?.maxTokens,
            timeoutMs: fresh.historian_timeout_ms,
            twoPass: fresh.historian?.two_pass === true,
            expandTools: fresh.historian?.expand_tools,
            autoPromote: fresh.memory?.auto_promote ?? true,
            userMemoriesEnabled: userObservationCollectionEnabled(fresh.dreamer),
            userObservationsRequested: userObservationsRequested(fresh.dreamer),
            commitClusterTrigger: fresh.commit_cluster_trigger,
            chunkTokens: deriveHistorianChunkTokens(
                resolveHistorianContextLimit(models.primary?.model),
            ),
        };
    };
    const historianModels = resolveHistorianModel(config, "opencode");
    const channel1: NonNullable<TransformDeps["channel1StateBySession"]> = new Map();
    const variants = new Map<string, string | undefined>();
    const agents = new Map<string, string>();
    const sessionDirectories = new Map<string, string>();
    const historyRefreshSessions = new Set<string>();
    registerSystemDateRefresh(historyRefreshSessions);
    const pendingMaterializationSessions = new Set<string>();
    const lastHeuristicsTurnId = new Map<string, string>();
    const commitSeenLastPass = new Map<string, boolean>();
    const restoredRows = new RestoredRowCache();
    const rawProviders = new Map<string, () => void>();
    cleanup.restoredRows = () => restoredRows.clear();
    cleanup.rawProviders = () => {
        for (const release of rawProviders.values()) release();
        rawProviders.clear();
    };
    let passDuties: ReturnType<typeof createChatMessageHook> | undefined;
    let toolDuties: ReturnType<typeof createToolExecuteAfterHook> | undefined;
    const droppedInputGuard = createDroppedInputGuard();
    const codeModeCalls = createCodeModeCallTracker();
    await context.tool.hook("execute.before", (draft) => {
        assertExecutableToolInput(droppedInputGuard, {
            sessionID: draft.sessionID,
            toolName: draft.tool,
            input: draft.input,
        });
        codeModeCalls.started(draft.tool, draft.id);
    });
    await context.tool.hook("execute.after", async (draft) => {
        // Decided before anything else so the outer call's own completion
        // always forgets its id, whatever its status.
        const nested = codeModeCalls.finished(draft.tool, draft.id);
        if (!db) return;
        if (draft.status && draft.status !== "completed") return;
        try {
            toolDuties ??= createToolExecuteAfterHook({ db, channel1StateBySession: channel1 });
            // Only text the model will receive, and that this hook can extend, is
            // handed to the duties. Anything else reaches them as an empty
            // output, which the reminder skips before counting, so a reminder
            // is never recorded as fired without being delivered.
            const view = modelFacingToolText(draft.result);
            const text = view?.text ?? "";
            const output = { output: text };
            await toolDuties({ ...draft, args: draft.input, nested }, output);
            // A result a Code Mode script receives stays exactly as the tool
            // returned it. If a duty rewrote an array result's text instead of
            // extending it (only the read cap for Magic Context's background
            // memory-mapping agent does), the result is left as it was.
            if (!nested && view && output.output !== text) view.deliver(output.output);
            const baseline = channel1.get(draft.sessionID);
            await deliverPendingChannel2(context, db, draft.sessionID, baseline);
        } catch (error) {
            log("[magic-context] v2 Channel 2 delivery deferred", error);
        }
    });
    let indexReconciler: ReturnType<typeof createMessageIndexReconciler> | undefined;
    cleanup.cancelIndexReconciliation = () => indexReconciler?.cancelAll();
    const pagedRead = {
        ...createV2RawMessageReader(
            openStoreReader,
            gaDatabasePath(getDataDir(), process.env.OPENCODE_CHANNEL ?? "latest"),
            undefined,
            hostLeavesOut ? "host" : "whole",
        ),
        get reconciliationWorker() {
            return (indexReconciler ??=
                !isDisposed() && db && isDatabasePersisted(db)
                    ? createMessageIndexReconciler(db, isDisposed, giveUpSignal)
                    : undefined);
        },
    };
    cleanup.indexReconciler = async () => {
        try {
            await indexReconciler?.stop();
        } finally {
            // Only now: a run that was still ending could have asked for another one.
            releaseReconciliationSource(pagedRead);
        }
    };
    const readLiveMessage = Object.assign(pagedRead.findById, {
        readBefore: pagedRead.readBefore,
    });
    // Commands can precede the first context pass after a restart. Their background
    // historian reads need the same durable v2 source as automatic historian work.
    const prepareHistorySession = (sessionID: string): void => {
        if (rawProviders.has(sessionID)) return;
        const provider = createV2RawMessageProvider(pagedRead, sessionID);
        if (provider.workerSource) provider.workerSource.historian = historianReads;
        rawProviders.set(sessionID, setBoundedRawMessageProvider(sessionID, provider));
    };
    if (db && isDatabasePersisted(db)) {
        const backfillDb = db;
        let running: Promise<void> | undefined;
        const timer = scheduleAfterBootQuiet(() => {
            running = runV2SessionProjectBackfill(
                backfillDb,
                openStoreReader,
                config.allow_home_project,
                shutdownSignal,
            )
                .then(() => {
                    if (shutdownSignal.aborted) return;
                    return backfillSessionActivity(
                        backfillDb,
                        "opencode",
                        (sessionId) => {
                            const reader = openStoreReader();
                            try {
                                return reader.latestMessageTime(sessionId);
                            } finally {
                                reader.close();
                            }
                        },
                        shutdownSignal,
                    );
                })
                .catch((error: unknown) => {
                    if (!shutdownSignal.aborted)
                        log("[session-project-backfill] OpenCode 2 backfill failed:", error);
                });
        });
        cleanup.backfill = (failedSetup) => {
            if (!failedSetup) return;
            clearTimeout(timer);
            return running;
        };
    }
    const readAllForConversion = (sessionID: string) =>
        readAllV2RawMessagesForConversion(openStoreReader, sessionID);
    // Refusal recovery only needs to know whether a user turn followed the refused
    // one, so it reads the rows from that message onward, never the whole session.
    const readRowsFrom = (sessionID: string, messageID: string) => {
        const reader = openStoreReader();
        try {
            const seq = reader.sequenceForId(sessionID, messageID);
            if (seq === undefined) return [];
            return reader.range(sessionID, seq - 1, reader.latestSequence(sessionID));
        } finally {
            reader.close();
        }
    };
    const rustRefusalRecovery = rustModeModuleClient
        ? createV2RustRefusalRecovery({
              context,
              moduleClient: rustModeModuleClient,
              readRowsFrom,
          })
        : undefined;
    const lkgSystems = new V2LkgSystemReplay();
    const unregisterSlotDrop = onSlotDrop((sessionID) => lkgSystems.forget(sessionID));
    cleanup.slotDrop = () => unregisterSlotDrop();
    let transform: ReturnType<typeof createTransform> | undefined;
    cleanup.lastGood = () => transform?.disposeLastGood();
    cleanup.transform = () => transform?.disposeRust();
    let systemPrompt: ReturnType<typeof createSystemPromptHashHandler> | undefined;
    const systemPromptRefreshSessions = new Set<string>();
    const tagger = createTagger();
    const deletedSessions = new DeletedSessionTombstones();
    cleanup.deletedSessions = () => deletedSessions.clear();
    const clearDeletedRows = (sessionID: string) => {
        if (!db) return;
        // Recorded first: maintenance retries a clear that fails.
        markSessionCleanupPending(db, sessionID);
        clearSession(db, sessionID, false, true);
    };
    // Sessions whose fork inheritance has been settled in this process (seeded,
    // declined, or not a fork), so the store is asked once per session.
    const forkSeedSettled = new Set<string>();
    /**
     * On the first pass for a session with no Magic Context state, inherit the
     * parent's state when the session is an OpenCode 2 fork. Runs before
     * anything on this pass can tag the session: a fork already tagged is
     * never copied into. A transient storage error is rethrown so the pass is
     * replayed or refused and the next one retries the seed; any other
     * failure is logged and the session goes on without inherited state.
     */
    const inheritForkState = (database: NonNullable<typeof db>, sessionID: string): void => {
        if (deletedSessions.has(sessionID) || forkSeedSettled.has(sessionID)) return;
        if (sessionHasMagicContextState(database, sessionID)) {
            forkSeedSettled.add(sessionID);
            return;
        }
        let reader: V2StoreReader | undefined;
        try {
            reader = openStoreReader();
            const outcome = seedV2ForkFromParent({
                db: database,
                store: reader,
                sessionId: sessionID,
            });
            forkSeedSettled.add(sessionID);
            if (outcome.kind === "seeded") {
                const { result } = outcome;
                sessionLog(
                    sessionID,
                    `v2 fork inheritance: seeded from ${outcome.parentSessionID} through the fork boundary; paired rows=${outcome.pairedRows} compartments=${result.compartmentsCopied} tags=${result.tagsCopied} pending_ops=${result.pendingOpsCopied} facts=${result.factsCopied} notes=${result.notesCopied}`,
                );
            } else if (outcome.kind === "parent-missing") {
                sessionLog(
                    sessionID,
                    `v2 fork inheritance: fork of ${outcome.parentSessionID} starts without inherited state (${outcome.reason})`,
                );
            } else if (outcome.kind === "destination-not-empty") {
                sessionLog(
                    sessionID,
                    `v2 fork inheritance: fork of ${outcome.parentSessionID} already has state; not copied again`,
                );
            }
        } catch (error) {
            if (isTransientSqliteError(error)) throw error;
            forkSeedSettled.add(sessionID);
            sessionLog(sessionID, "v2 fork inheritance failed; continuing without it:", error);
        } finally {
            reader?.close();
        }
    };
    /**
     * Record the provider's usage for the session's latest reply. Returns true only
     * when that could not be done safely (the context database is not durable, or a
     * store could not be read); the usage figure itself never makes a turn unsafe.
     * At the start of a pass, a lost write lock is thrown for the pass to handle.
     */
    const latestLkgResponseIds = new BoundedSessionMap<string | undefined>(1000);
    const recordUsage = async (
        draft: Pick<SessionContext, "sessionID" | "model"> & Partial<Pick<SessionContext, "agent">>,
        passStarting = false,
        signal?: AbortSignal,
    ): Promise<boolean> => {
        let unsafe = false;
        try {
            // A turn may await the one in-flight recovery; unlike setup it needs
            // durable state before transforming. Process discovery yields meanwhile.
            await storage.probe();
            if (signal?.aborted) return false;
            db = storage.require();
            getOrCreateSessionMeta(db, draft.sessionID);
            const reader = openStoreReader();
            try {
                const latest = reader.latestAssistant(draft.sessionID);
                latestLkgResponseIds.set(draft.sessionID, latest?.id);
                try {
                    bindV2SystemPromptResponse(draft.sessionID, reader);
                } catch (error) {
                    sessionLog(
                        draft.sessionID,
                        "v2 response ownership unavailable; keeping system identity pending",
                        error,
                    );
                }
                // The previous pass's busting or system-change decision belongs to
                // the reply its request produced. Best-effort; never refuses a turn.
                bindV2TransformDecision({
                    db,
                    sessionId: draft.sessionID,
                    reader,
                    passStarting,
                });
                if (latest)
                    noteLkgProviderResponse({
                        sessionId: draft.sessionID,
                        responseId: latest.id,
                        modelKey:
                            latest.data.model?.providerID && latest.data.model?.id
                                ? `${latest.data.model.providerID}/${latest.data.model.id}`
                                : undefined,
                        inputTokens: lkgProviderInputTotal(latest.data.tokens),
                        completedAt: latest.data.time?.completed,
                        createdAt: latest.data.time?.created ?? latest.time_created,
                        finish: latest.data.finish,
                        error: latest.data.error,
                        v2: true,
                    });
                const draftModelKey = `${draft.model.providerID}/${draft.model.id}`;
                if (!queriedModels.has(draftModelKey)) {
                    const catalogGeneration = fitCatalogGeneration;
                    let catalog: unknown;
                    let catalogFailed = false;
                    try {
                        catalog = await Promise.resolve(context.model.list());
                        if (signal?.aborted) return false;
                    } catch (error) {
                        if (signal?.aborted) return false;
                        // The transform's fit guard, not just usage math, needs
                        // the selected model's window. Retry the catalog next pass.
                        if (
                            !useV2DraftModelLimits(
                                draft.model.providerID,
                                draft.model.id,
                                draft.model.limit,
                            )
                        )
                            throw error;
                        catalogFailed = true;
                    }
                    if (!catalogFailed) {
                        const listed = catalogProvidersPayload(catalog);
                        rememberImageBudgetModels(listed, catalogGeneration);
                        const providers = new Map(
                            listed.map((provider) => [provider.id, provider]),
                        );
                        const listedModels = providers.get(draft.model.providerID)?.models;
                        const draftOnlyModelKey =
                            listedModels && Object.hasOwn(listedModels, draft.model.id)
                                ? undefined
                                : draftModelKey;
                        for (const model of catalogModels(catalog, draft.model)) {
                            rawLimits.set(`${model.providerID}/${model.id}`, model.limit);
                            const provider = providers.get(model.providerID) ?? {
                                id: model.providerID,
                                models: {},
                            };
                            // The host list supplies capabilities; the outgoing draft
                            // supplies any more specific limits for the selected model.
                            const row = provider.models[model.id];
                            const catalogLimit = row?.limit;
                            provider.models[model.id] = {
                                ...row,
                                limit: {
                                    ...(catalogLimit && typeof catalogLimit === "object"
                                        ? catalogLimit
                                        : {}),
                                    ...model.limit,
                                },
                            };
                            providers.set(model.providerID, provider);
                        }
                        await refreshModelLimitsFromApi(
                            {
                                config: {
                                    providers: async () => ({
                                        data: { providers: [...providers.values()] },
                                    }),
                                },
                            },
                            { mode: "merge", draftOnlyModelKey },
                        );
                        if (signal?.aborted) return false;
                        queriedModels.add(draftModelKey);
                    }
                }
                const usageDb = db;
                const limitFor = (providerID: string, modelID: string) => {
                    const modelKey = `${providerID}/${modelID}`;
                    const rawLimit = rawLimits.get(modelKey);
                    // The shared catalog rejects unusually small limits, but a
                    // provider may explicitly configure a valid small context window.
                    return rawLimit && !isSaneLimit(rawLimit.context)
                        ? (resolveLimit(rawLimit, providerID, modelID) ?? 0)
                        : resolveContextLimit(providerID, modelID, {
                              db: usageDb,
                              sessionID: draft.sessionID,
                          });
                };
                const reading = resolveUsageReading({
                    rowModel: latest?.data.model,
                    draftModel: { providerID: draft.model.providerID, id: draft.model.id },
                    tokens: latest?.data.tokens,
                    content: latest?.data.content,
                    // Completion is authoritative. Legacy finish-only rows use a
                    // stable stored message time, never the time of this reread.
                    completed:
                        latest?.data.time?.completed ??
                        (latest?.data.finish
                            ? (latest.data.time?.streamed ?? latest.data.time?.created)
                            : undefined),
                    finish: latest?.data.finish,
                    error: latest?.data.error,
                    limitFor,
                });
                if (reading) {
                    persistV2UsageReading({
                        db: usageDb,
                        sessionID: draft.sessionID,
                        draftModel: draft.model,
                        reading,
                        contextUsageMap: usage,
                        limitFor,
                    });
                }
            } finally {
                reader.close();
            }
        } catch (error) {
            if (signal?.aborted) return false;
            // A lost lock is for the pass to handle: it sends the last good request
            // again or shows the storage notice. Refusing here ends the turn silently.
            if (passStarting && !compactionOff && isTransientSqliteError(error)) throw error;
            if (
                storage.current() ||
                !storage.reason() ||
                (failClosedBlockingEnabled && !shouldBypassFailClosedBlock({ agent: draft.agent }))
            )
                reportPreProviderRefusal(draft.sessionID, error);
            unsafe = true;
        }
        return unsafe;
    };
    // A matching KV record alone does not mean the request used the legacy wrapper.
    const servedLegacyCarriers = new BoundedSessionMap<ServedLegacyCarrier>(1000);
    const matchesServedLegacyCarrier = async (
        sessionID: string,
        reader: V2StoreReader,
        served: ServedLegacyCarrier,
    ) => {
        const cut = reader.latestCompaction(sessionID);
        if (
            !cut ||
            !isLocalCheckpoint(cut) ||
            reader.hostIdentity() !== served.source ||
            cut.id !== served.id ||
            cut.seq !== served.seq ||
            foldDigest(cut.data.summary ?? "") !== served.summaryDigest
        )
            return false;
        const owner = await folds.read(sessionID);
        return (
            owner?.cutSeq === cut.seq &&
            owner.submittedSha === served.summaryDigest &&
            ownsCheckpoint(owner, cut.id) &&
            servableCarrier(owner.renderedSummary ?? owner.submitted, owner.head) &&
            (await nativeFoldReplay?.canBootstrapLegacy(sessionID)) === true &&
            servedLegacyCarriers.peek(sessionID) === served
        );
    };
    const hostFolds =
        nativeFoldReplay && nativeFoldMemory
            ? new HostFoldPolicy({
                  session: context.session,
                  storage: nativeFoldMemory,
                  openReader: openStoreReader,
                  canReplay: (sessionID, reader) => nativeFoldReplay.canReplay(sessionID, reader),
                  canFold: async (sessionID, reader, recoverLegacy) => {
                      const meta = getOrCreateSessionMeta(storage.require(), sessionID);
                      const summary = [
                          servedModuleM0Text(sessionID),
                          await nativeFoldReplay.baseline(sessionID),
                          meta.cachedM0Bytes?.toString("utf8"),
                      ].find(isHistoryHead);
                      if (meta.isSubagent || !isHistoryHead(summary)) return false;
                      const served = recoverLegacy
                          ? servedLegacyCarriers.peek(sessionID)
                          : undefined;
                      const matches = served
                          ? (source: V2StoreReader) =>
                                matchesServedLegacyCarrier(sessionID, source, served)
                          : undefined;
                      const decision = await nativeFoldReplay.canFold(
                          sessionID,
                          reader,
                          matches && (() => matches(reader)),
                      );
                      return decision === "recover-legacy" && matches
                          ? {
                                matches,
                                logFailure: (reason: string) =>
                                    sessionLog(
                                        sessionID,
                                        `v3 host fold: legacy checkpoint recovery failed: ${JSON.stringify(reason)}; run a manual /compact to recover`,
                                    ),
                            }
                          : decision === true;
                  },
                  threshold: Number(process.env.MC_OC2_HOST_FOLD_ROWS ?? 1000),
                  log: sessionLog,
              })
            : undefined;
    const hostFoldIdle = hostFolds
        ? new HostFoldIdle((sessionID, eligible, recoverLegacy) =>
              hostFolds.idle(sessionID, eligible, recoverLegacy),
          )
        : undefined;
    const considerPublishedHostFold = (sessionID: string) => {
        if (rustModeModuleClient) return;
        // The next draft may preserve recent reasoning signed against its prefix.
        // An unchanged checkpoint leaves that hold intact; different system
        // instructions already change the bytes the cache and signatures cover.
        hostFoldIdle?.published(sessionID, () => {
            if (!db) return false;
            try {
                const reading = loadPersistedUsage(db, sessionID);
                if (!reading) return false;
                const threshold = resolveExecuteThresholdDetail(
                    config.execute_threshold_percentage,
                    reading.lastObservedModelKey ?? undefined,
                    65,
                    {
                        tokensConfig: config.execute_threshold_tokens,
                        contextLimit: reading.lastUsageContextLimit,
                        sessionId: sessionID,
                    },
                );
                return publishedHistoryCanRide({
                    directoryResolved: sessionDirectories.has(sessionID),
                    percentage: reading.usage.percentage,
                    executeThreshold: threshold.percentage,
                    publishedEnd: getLastCompartmentEndMessageId(db, sessionID),
                    servedEnd: readSessionMeta(db, sessionID).cachedM0TrimBoundaryId ?? null,
                });
            } catch {
                // Without a usable reading the existing idle TTL path still owns folding.
                return false;
            }
        });
    };
    cleanup.idle = () => {
        generateReplay.dispose();
        messageTimesCache.clear();
        recoveredInstructions.clear();
        servedLegacyCarriers.clear();
        loggedUncoveredCheckpoints.clear();
        hostFoldIdle?.dispose();
    };
    /**
     * Arm thinking-binding recovery when a host failure event carries the
     * binding 400, so the next pass strips the rejected thinking instead of
     * resending it. Same conditions as OpenCode 1's event handler: managed
     * mode (compaction on) and a prefix-bound model.
     */
    const armBindingRecoveryFromEvent = (
        sessionID: string,
        error: unknown,
        source: string | undefined,
    ): void => {
        if (error === undefined || !db || compactionOff) return;
        const model = liveModels.get(sessionID);
        try {
            armThinkingBindingRecoveryFromError({
                db,
                sessionId: sessionID,
                error,
                providerID: model?.providerID,
                modelID: model?.modelID,
                source: source ?? "session event",
            });
        } catch (armError) {
            log("[magic-context] v2 thinking binding recovery arm failed", armError);
        }
    };
    /**
     * Arm the latest-turn thinking recovery when a host failure event carries
     * the provider's refusal of the latest assistant turn's thinking. Returns
     * whether the error was that refusal, so the caller does not also treat it
     * as a binding 400.
     */
    const armLatestThinkingFromEvent = (sessionID: string, error: unknown): boolean => {
        if (error === undefined || !db || compactionOff) return false;
        const model = liveModels.get(sessionID);
        try {
            return armLatestThinkingRecoveryFromError({
                db,
                sessionId: sessionID,
                error,
                providerID: model?.providerID,
                modelID: model?.modelID,
            });
        } catch (armError) {
            log("[magic-context] v2 latest-thinking recovery arm failed", armError);
            return false;
        }
    };
    const usageController = new AbortController();
    // A committed revert deletes its target and every later row. Retired
    // instruction rows are remembered up to a host `seq`; it must not reach
    // past the last row the revert kept, or a row the host writes later at a
    // reused `seq` (possible after a host store migration) would be left out.
    // The last kept row was read when the revert was staged; without that, the
    // commit event's own `seq` lies above every kept row and below every row
    // written after it. With neither, the value is left as it is.
    const lowerRetiredInstructionsOnRevert = (
        database: NonNullable<typeof db>,
        sessionID: string,
        event: {
            data?: { to?: string };
            durable?: { aggregateID?: unknown; seq?: unknown };
        },
    ) => {
        try {
            let before = revertMessageCleanup.stagedPredecessor(sessionID, event.data?.to);
            const commitSeq = event.durable?.seq;
            if (
                before === undefined &&
                event.durable?.aggregateID === sessionID &&
                typeof commitSeq === "number" &&
                Number.isSafeInteger(commitSeq)
            ) {
                const reader = openStoreReader();
                try {
                    before = reader.highestSequenceBelow(sessionID, commitSeq);
                } finally {
                    reader.close();
                }
            }
            if (before === undefined) {
                sessionLog(
                    sessionID,
                    "committed revert: last kept row unknown; retired instruction rows left as they are",
                );
                return;
            }
            lowerRetiredInstructionThrough(database, sessionID, before);
        } catch (error) {
            sessionLog(sessionID, "committed revert: retired instruction rows not updated:", error);
        }
    };
    cleanup.abortUsage = () => {
        usageController.abort();
        hiddenModelActivity.dispose();
        httpRefusalCounts.dispose();
    };
    const usageDone = (async () => {
        let retry = 0;
        while (!usageController.signal.aborted) {
            const subscribedAt = Date.now();
            try {
                for await (const value of context.event.subscribe({
                    signal: usageController.signal,
                    types: USAGE_EVENT_TYPES,
                })) {
                    if (usageController.signal.aborted) break;
                    const event = value as {
                        type?: string;
                        data?: {
                            sessionID?: string;
                            assistantMessageID?: string;
                            error?: unknown;
                            revert?: { messageID?: unknown };
                            to?: string;
                        };
                        durable?: { aggregateID?: unknown; seq?: unknown };
                    };
                    if (typeof event?.type !== "string" || !USAGE_EVENT_TYPES.includes(event.type))
                        continue;
                    try {
                        // A provider or model reload can change the limit for the same
                        // model key. Drop the one-time catalog reads so the next pass
                        // re-reads the live limit.
                        if (event.type === "provider.updated" || event.type === "model.updated") {
                            queriedModels.clear();
                            fitCatalogGeneration++;
                            checkedFitModels.clear();
                            imageBudgetModels.clear();
                            continue;
                        }
                        if (!event.data?.sessionID) continue;
                        const sessionID = event.data.sessionID;
                        if (event.type === "session.created") {
                            // An import, or a create call with a known id, brings a
                            // deleted chat back. It is an ordinary chat again.
                            deletedSessions.delete(sessionID);
                            try {
                                if (db) withdrawSessionCleanup(db, sessionID);
                            } catch (error) {
                                sessionLog(
                                    sessionID,
                                    "v2 withdrawing the clean-up of a chat that came back failed:",
                                    error,
                                );
                            }
                            continue;
                        }
                        observeSyntheticAdmissionEvent(context, event);
                        const reverted =
                            event.type === "session.revert.staged" ||
                            event.type === "session.revert.cleared" ||
                            event.type === "session.revert.committed";
                        if (reverted || event.type === "session.deleted")
                            httpRefusalCounts.accept(sessionID);
                        if (
                            event.type === "session.step.failed" &&
                            !isProviderSizeRefusal(event.data.error)
                        )
                            httpRefusalCounts.release(sessionID, true);
                        overflowRecovery.observeTerminal(event, (id, messageID) => {
                            const reader = openStoreReader();
                            try {
                                const latest = reader.latestAssistant(id);
                                if (messageID && latest?.id !== messageID) return undefined;
                                const row = messageID ? reader.messageById(id, messageID) : latest;
                                return row
                                    ? { id: row.id, model: row.data.model, error: row.data.error }
                                    : undefined;
                            } finally {
                                reader.close();
                            }
                        });
                        // A transport without the HTTP hooks (the WebSocket that carries
                        // OpenAI main turns) reports a request's outcome only here. A
                        // finished step accepted its request; a step of an assistant row
                        // that was already present when the pass prepared is an older
                        // step and must not release the current pass.
                        if (event.type === "session.step.ended") {
                            const pass = refusalCounts.latestForTerminalFailure(
                                sessionID,
                                event.data.assistantMessageID,
                            );
                            if (pass) refusalCounts.discardPreparation(sessionID, pass);
                        }
                        if (
                            event.type === "session.execution.succeeded" ||
                            event.type === "session.execution.failed" ||
                            event.type === "session.execution.interrupted"
                        )
                            httpRefusalCounts.endRun(sessionID);
                        if (event.type === "session.revert.staged" && db) {
                            revertMessageCleanup.captureStageProof(
                                sessionID,
                                event.data.revert?.messageID,
                            );
                        }
                        if (event.type === "session.revert.cleared") {
                            revertMessageCleanup.discardStageProof(sessionID);
                        }
                        if (event.type === "session.deleted")
                            revertMessageCleanup.forgetSession(sessionID);
                        if (event.type === "session.revert.committed") {
                            dropServedRecord(sessionID, "host_edit");
                            if (db) {
                                // The host deleted `to` and every later row: take the same
                                // messages out of the search index.
                                const indexDb = db;
                                withoutSqliteTransformPass(() => {
                                    scheduleClearAndReindex(
                                        indexDb,
                                        sessionID,
                                        pagedRead,
                                        event.data?.to,
                                    );
                                    lowerRetiredInstructionsOnRevert(indexDb, sessionID, event);
                                    try {
                                        if (
                                            revertMessageCleanup.pruneOnCommit(
                                                indexDb,
                                                sessionID,
                                                event.data?.to,
                                                !compactionOff && !rustModeModuleClient,
                                            )
                                        ) {
                                            tagger.cleanup(sessionID);
                                            transform?.invalidateRustWireState(sessionID);
                                            revertMessageCleanup.retireProvenHistory(
                                                indexDb,
                                                sessionID,
                                            );
                                        }
                                    } catch (error) {
                                        sessionLog(
                                            sessionID,
                                            "committed revert message cleanup failed:",
                                            error,
                                        );
                                    }
                                });
                            }
                        }
                        if (
                            event.type === "session.execution.started" ||
                            event.type === "session.execution.interrupted"
                        ) {
                            hostFoldIdle?.active(sessionID);
                            continue;
                        }
                        if (reverted) {
                            nativeFoldReplay?.onEvent(event);
                            restoredRows.forget(sessionID);
                            messageTimesCache.delete(sessionID);
                            generateReplay.forget(sessionID);
                        }
                        if (
                            event.type === "session.step.started" ||
                            event.type === "session.step.ended" ||
                            event.type === "session.step.failed"
                        ) {
                            const messageID = event.data.assistantMessageID;
                            if (typeof messageID === "string") {
                                messageTimesCache.deleteMessage(sessionID, messageID);
                                // Text parts are persisted before the terminal step, without
                                // changing the row's sequence. Refresh only that assistant row.
                                if (db && event.type !== "session.step.started")
                                    scheduleIncrementalIndex(
                                        db,
                                        sessionID,
                                        messageID,
                                        readLiveMessage,
                                    );
                            }
                        }
                        // A failed step carries the provider error itself; a
                        // binding 400 or a refusal of the latest turn's thinking
                        // may reach this loop only that way.
                        if (
                            event.type === "session.step.failed" &&
                            !armLatestThinkingFromEvent(sessionID, event.data.error)
                        )
                            armBindingRecoveryFromEvent(
                                sessionID,
                                event.data.error,
                                "session.step.failed",
                            );
                        if (event.type === "session.execution.failed") {
                            hostFoldIdle?.active(sessionID);
                            const error = hiddenTerminalError(event);
                            if (error !== undefined && hiddenChildHook.owns(sessionID))
                                hiddenSessionErrors.set(sessionID, error);
                            if (error !== undefined && db && !compactionOff) {
                                if (!armLatestThinkingFromEvent(sessionID, error))
                                    armBindingRecoveryFromEvent(sessionID, error, event.type);
                            }
                            continue;
                        }
                        if (event.type === "session.deleted") {
                            clearTailHygieneSnapshot(sessionID);
                            sharedLkgEntryDigests.forget(sessionID);
                            indexReconciler?.forget(sessionID);
                            forgetDeletedSessionIndex(sessionID);
                            recoveredInstructions.delete(sessionID);
                            overflowRecovery.forget(sessionID);
                            hostFoldIdle?.active(sessionID);
                            clearLkgMeasuredRequest(sessionID);
                            dropServedRecord(sessionID, "session_deleted");
                            deletedSessions.add(sessionID);
                            forkSeedSettled.delete(sessionID);
                            servedLegacyCarriers.delete(sessionID);
                            // A failed store clear (a busy writer lock, say) must not skip
                            // the in-memory cleanup below: the pending-cleanup marker
                            // retries the rows later, but nothing retries this map
                            // cleanup. The store error is still rethrown and logged below.
                            const failures: unknown[] = [];
                            try {
                                transform?.clearSessionLogState(sessionID);
                                clearDeletedRows(sessionID);
                            } catch (error) {
                                failures.push(error);
                            }
                            try {
                                historianReads.forget(sessionID);
                                rawProviders.get(sessionID)?.();
                                rawProviders.delete(sessionID);
                                usage.delete(sessionID);
                                messageTimesCache.delete(sessionID);
                                hiddenSessionErrors.delete(sessionID);
                                storageNoticeBySession.delete(sessionID);
                                liveModels.delete(sessionID);
                                variants.delete(sessionID);
                                agents.delete(sessionID);
                                channel1.delete(sessionID);
                                commitSeenLastPass.delete(sessionID);
                                clearEmbedSessionState(sessionID);
                                historyRefreshSessions.delete(sessionID);
                                clearPendingMaterialization(
                                    pendingMaterializationSessions,
                                    sessionID,
                                );
                                lastHeuristicsTurnId.delete(sessionID);
                                restoredRows.forget(sessionID);
                                generateReplay.forget(sessionID);
                                dropSlot(sessionID, "session_deleted");
                                systemPromptRefreshSessions.delete(sessionID);
                                systemPrompt?.clearSession(sessionID);
                                tagger.cleanup(sessionID);
                                if (nativeFoldReplay) await nativeFoldReplay.forget(sessionID);
                                else await forgetNativeFoldProvenance(context.storage, sessionID);
                                if (usageController.signal.aborted) break;
                            } catch (error) {
                                failures.push(error);
                            }
                            if (failures.length === 1) throw failures[0];
                            if (failures.length > 1)
                                throw new AggregateError(
                                    failures,
                                    "session deletion failed in both the store clear and the in-memory cleanup",
                                );
                            continue;
                        }
                        if (event.type !== "session.execution.succeeded") continue;
                        const model = liveModels.get(sessionID);
                        if (model) {
                            await recordUsage(
                                {
                                    sessionID,
                                    model: { providerID: model.providerID, id: model.modelID },
                                },
                                false,
                                giveUpSignal,
                            );
                            if (giveUpSignal.aborted) break;
                            // Use the TTL already frozen by the served request, not
                            // a live config edit made while its cache is still warm.
                            // Usage may finish draining after disposal cancels idle folds.
                            if (!compactionOff && !isDisposed()) {
                                if (db) {
                                    const meta = getOrCreateSessionMeta(db, sessionID);
                                    // A successful execution confirms the preceding
                                    // context pass served its legacy checkpoint wrapper.
                                    hostFoldIdle?.idle(
                                        sessionID,
                                        meta.cacheTtl,
                                        meta.lastResponseTime,
                                        true,
                                    );
                                    considerPublishedHostFold(sessionID);
                                }
                            }
                        }
                    } catch (error) {
                        if (giveUpSignal.aborted) break;
                        log(
                            `[magic-context] v2 event handler failed (type=${event.type ?? "unknown"}, session=${event.data?.sessionID ?? "none"})`,
                            error,
                        );
                    }
                }
            } catch (error) {
                if (!usageController.signal.aborted)
                    log("[magic-context] v2 usage subscription failed", error);
            } finally {
                // While the stream was down, an event that cancelled or replaced a
                // pending undo may have been missed, so the records taken when undos
                // were first announced can describe the wrong messages. Drop them all:
                // a later commit then finds no record and deletes nothing.
                revertMessageCleanup.discardAllStageProofs();
            }
            if (usageController.signal.aborted) break;
            retry = await waitForEventSubscriptionRetry(
                usageController.signal,
                subscribedAt,
                retry,
            );
        }
    })();
    cleanup.joinUsage = () => usageDone;
    /** The render options a fold of this compaction request's session uses. */
    const m0RenderOptions = (draft: SessionContext, store: Database, state: SessionMeta) => {
        const modelKey = `${draft.model.providerID}/${draft.model.id}`;
        const contextLimit =
            resolveContextLimit(draft.model.providerID, draft.model.id, {
                db: store,
                sessionID: draft.sessionID,
            }) ||
            draft.model.limit?.context ||
            (state.lastObservedModelKey === modelKey ? state.lastUsageContextLimit : undefined);
        return {
            ...createM0RenderOptions(
                {
                    ...createV2TransformFeatureDeps(
                        config,
                        compactionOff,
                        directory,
                        embeddings.ensureRegistered,
                    ),
                    ...createV2ThresholdDeps(config),
                },
                usage.get(draft.sessionID)?.usage ?? { percentage: 0, inputTokens: 0 },
                modelKey,
                contextLimit,
                resolveProjectIdentityForSession(directory, config.allow_home_project),
            ),
            db: store,
            sessionId: draft.sessionID,
            state,
            projectDirectory: directory,
            hardSignals: {
                // Reuse the systemPromptHash saved by the system hook after it has
                // resolved guidance, presets and the date. Hashing the raw compaction
                // draft instead would make the next unchanged context pass rebuild the
                // cached head. Compaction can run before the system hook, so an
                // unknown identity stays empty for that hook to initialize.
                systemHash: state.systemPromptHash ?? "",
                toolSetHash: getCurrentToolSetHash(
                    draft.model.providerID,
                    draft.model.id,
                    draft.agent,
                    draft.sessionID,
                ),
                toolDefinitionsHash: toolDefinitionsHashes.get(draft.sessionID),
                modelKey,
                // materializeM0 does not read cacheExpired, and no fold decision
                // does: this fold always renders fresh bytes and keys its markers
                // from the system and model hashes.
                cacheExpired: false,
                lastResponseTime: state.lastResponseTime,
            },
        };
    };
    const materialize = (draft: SessionContext) => {
        db = storage.require();
        const state = getOrCreateSessionMeta(db, draft.sessionID);
        return materializeM0(m0RenderOptions(draft, db, state)).m0Text;
    };
    /**
     * The history head a compaction request with no running checkpoint row
     * stands for, rendered without keeping anything. OpenCode asks for a summary
     * without a row when it prepares a compaction in the background after a
     * high-usage reply (2.3.1 and later, on by default), for its automatic
     * checkpoints on several versions, and on older hosts for a model in
     * provider compaction mode. Nothing is cut at that moment and the host may
     * never install the prepared summary, but the next context pass serves
     * whatever baseline is stored. Storing this render would change the
     * provider's cached prefix on a pass that believes it replays it unchanged,
     * without landing queued reductions or the thinking handling a real fold
     * gets. So this renders without a single write: the session's metadata is
     * read, not created (creating it could also use up the attempts to learn
     * whether the session is a subagent), and no stored column changes.
     */
    const renderUnkeptBaseline = (draft: SessionContext) => {
        const store = storage.require();
        const state = readSessionMeta(store, draft.sessionID);
        return materializeM0(m0RenderOptions(draft, store, state), { persist: false }).m0Text;
    };
    /**
     * Note, before the host's checkpoint hides them, how the host has rendered
     * answers the provider cut off. Without the note those rows count as put
     * back by an earlier release and stay whole until the next prefix rebuild,
     * so a failed write costs no cached prefix and never stops the checkpoint.
     */
    const recordCheckpointStart = (sessionID: string, reader: V2StoreReader, running: number) => {
        try {
            const saved = recordCutOffCheckpoint(storage.require(), sessionID, {
                previous: reader.latestCompaction(sessionID)?.seq,
                running,
                hostLeavesOut,
            });
            if (saved) return;
            sessionLog(sessionID, "v2 cut-off answers: checkpoint note not saved");
        } catch (error) {
            sessionLog(sessionID, "v2 cut-off answers: checkpoint note not saved:", error);
        }
    };
    /**
     * After a sent request: forget the recorded removal for rows the history
     * summary now stands for, as far as the summary covers them whole.
     */
    const forgetCoveredCutOffs = (sessionID: string) => {
        if (!db || rustModeModuleClient) return;
        try {
            if (!cutOffSpans(db, sessionID).some((span) => span.rendering === "trimmed")) return;
            const end = db
                .prepare(
                    "SELECT cached_m0_last_baseline_end_message_id AS id FROM session_meta WHERE session_id=? AND cached_m0_bytes IS NOT NULL",
                )
                .get(sessionID) as { id: string | null } | null | undefined;
            if (!end?.id) return;
            const reader = openStoreReader();
            try {
                const seq = reader.sequenceForId(sessionID, end.id);
                if (seq === undefined) return;
                forgetCoveredCutOffRows(
                    db,
                    sessionID,
                    hasUnsummarizedBlocks(db, reader, sessionID, end.id) ? seq - 1 : seq,
                );
            } finally {
                reader.close();
            }
        } catch (error) {
            // Nothing depends on it; the next pass tries again.
            sessionLog(sessionID, "v2 cut-off answers: covered rows not forgotten:", error);
        }
    };
    /**
     * The next request starts with another history head than the provider has
     * cached, so the whole prefix is written anew. Queued drops are applied in
     * that same request, and signed thinking bound to the old bytes leaves with
     * it (see host-checkpoint-ride.ts).
     */
    const rideChangedHead = (sessionID: string, previousCoverage: number | null) => {
        noteHostCheckpointCommit(sessionID, { changed: true, previousCoverage });
        requestPendingMaterialization(pendingMaterializationSessions, sessionID, "host_compaction");
    };
    /**
     * Ask for the rebuild a changed head is still owed. Every pass asks the
     * store, because this process may not know: it can have started after the
     * manual /compact, or another process on the same store committed the head.
     * A subagent's requests carry no head, so none of them could settle it.
     */
    const resumeHostCheckpointRide = (db: Database, sessionID: string) => {
        if (storedSubagentMode(db, sessionID) === true) return;
        const owed = owedHostCheckpointHead(db, sessionID);
        if (owed) rideChangedHead(sessionID, owed.previousCoverage);
    };
    const runCompaction = async (draft: SessionContext, recovery?: RunningLegacyRecovery) => {
        if (nativeFoldReplay) rememberHostMedia(draft.messages);
        let openedReader: V2StoreReader | undefined;
        try {
            const reader = (openedReader = openStoreReader());
            // Compaction may precede the first context callback. Wait for the pending
            // database open instead of refusing while its asynchronous probe is running.
            await storage.probe();
            const running = reader.latestRunningCompaction(draft.sessionID);
            // The row may become visible while the storage probe yields.
            recovery ??= hostFolds?.runningRecovery(draft.sessionID, () => running?.id);
            checkPoolDrain();
            // A request with no running row stores nothing.
            if (running) recordCheckpointStart(draft.sessionID, reader, running.seq);
            const watermark = reader.latestSequenceForIds(
                draft.sessionID,
                draft.messages.flatMap((message) => (message.id ? [message.id] : [])),
            );
            const attempt = running && nativeFoldMemory?.admission(draft.sessionID, running.id);
            if (
                recovery &&
                (running?.id !== recovery.id ||
                    attempt?.status !== "pending" ||
                    !attempt.owner_token ||
                    !(await recovery.matches(reader)))
            )
                throw new V2ContextRefusal(
                    "The served legacy checkpoint changed before admission.",
                );
            const manual =
                !recovery &&
                running?.data.reason === "manual" &&
                !(attempt?.status === "pending" && attempt.owner_token);
            const manualAdmission = manual || recovery !== undefined;
            // The host can ask for a checkpoint while retrying without starting
            // compaction. Only a running manual compaction clears the count here;
            // the next transform checks whether an automatic checkpoint cut history.
            if (manual) httpRefusalCounts.accept(draft.sessionID);
            // In Rust mode the module composes m[0] and the host renders none, so the
            // checkpoint has to be the module's own baseline. Composing a TypeScript one
            // here would give the session two different histories: the one the host
            // stores in its checkpoint and the one the module keeps serving.
            const moduleBaseline = rustModeModuleClient
                ? servedModuleM0Text(draft.sessionID)
                : undefined;
            // Every requested host checkpoint needs an explicit Magic Context account.
            // Leaving `result` unset is not an option.
            // On GA 2.0.5 an unanswered request is not a polite decline: the host
            // summarizes with its own model and, when that answer is not in the
            // template it requires, records a `compaction.failed` row and ends the
            // turn with idle outcome=failed. Measured on the real host, a session
            // whose hook declined produced a failed compaction and no provider
            // request at all on every turn after the first. When the module has
            // served nothing yet there is no module baseline to answer with, so the
            // TypeScript one is supplied instead: still Magic Context's own account
            // of the session, rather than a host-composed summary of history the
            // module never served, or a dead turn.
            const source = !rustModeModuleClient
                ? "typescript"
                : moduleBaseline === null
                  ? "typescript_fallback"
                  : "module";
            if (nativeFoldReplay) {
                try {
                    // A request with no running checkpoint row only reads the session's
                    // metadata: creating it could use up the attempts to learn whether
                    // the session is a subagent before its first context pass.
                    const state = running
                        ? getOrCreateSessionMeta(storage.require(), draft.sessionID)
                        : readSessionMeta(storage.require(), draft.sessionID);
                    const staged =
                        manualAdmission && moduleBaseline == null
                            ? stageManualBaseline(storage.require(), draft.sessionID, () =>
                                  materialize(draft),
                              )
                            : undefined;
                    const publishedHistory = Boolean(
                        storage
                            .require()
                            .prepare("SELECT 1 FROM compartments WHERE session_id = ? LIMIT 1")
                            .get(draft.sessionID),
                    );
                    // Published history in the frozen baseline (M0) answers with
                    // those bytes. If history is only in the incremental update
                    // (M1), keep the frozen baseline and replay the update unchanged.
                    // With no history, use the fixed raw-history account without
                    // replacing either provider history head. Every candidate is
                    // Magic Context's own state: the host's stored checkpoint text
                    // is the fixed note, never a history head.
                    const owned = await folds.read(draft.sessionID);
                    const candidate = [
                        moduleBaseline,
                        await nativeFoldReplay.baseline(draft.sessionID),
                        state.cachedM0Bytes?.toString("utf8"),
                        owned?.head ?? owned?.submitted,
                    ].find(
                        (value) =>
                            value !== RAW_HISTORY_ACCOUNT &&
                            !isCheckpointNote(value) &&
                            ((publishedHistory && value?.includes("<session-history>")) ||
                                hasFoldSummary(value)),
                    );
                    const manualHistory =
                        manualAdmission && hasFoldSummary(staged?.summary ?? moduleBaseline);
                    if (recovery && !manualHistory)
                        throw new V2ContextRefusal("Manual compaction has no renderable history.");
                    const summary = manualHistory
                        ? (staged?.summary ?? candidate ?? RAW_HISTORY_ACCOUNT)
                        : (candidate ?? RAW_HISTORY_ACCOUNT);
                    const manualReplay =
                        manualHistory && summary
                            ? await nativeFoldReplay.prepareManualFold(
                                  draft.sessionID,
                                  reader,
                                  staged
                                      ? staged.boundaryID
                                      : (
                                            storage
                                                .require()
                                                .prepare(
                                                    "SELECT cached_m0_last_baseline_end_message_id AS id FROM session_meta WHERE session_id = ?",
                                                )
                                                .get(draft.sessionID) as { id: string | null }
                                        ).id,
                                  summary,
                                  staged?.headChanged,
                              )
                            : undefined;
                    if (
                        (hasFoldSummary(summary) || publishedHistory) &&
                        (await nativeFoldReplay.supply({
                            draft,
                            reader,
                            previousCut: reader.latestCompaction(draft.sessionID),
                            summary,
                            checkpointText: CHECKPOINT_NOTE,
                            manual: manualReplay
                                ? { replay: manualReplay, commit: () => staged?.commit() }
                                : undefined,
                            expectedRunningID: recovery?.id,
                            onRefusal: recovery
                                ? (reason) => {
                                      throw new V2ContextRefusal(reason);
                                  }
                                : undefined,
                        }))
                    ) {
                        if (manualHistory) {
                            dropSlot(draft.sessionID, "manual host compaction");
                            generateReplay.forget(draft.sessionID);
                            restoredRows.forget(draft.sessionID);
                            historyRefreshSessions.add(draft.sessionID);
                            // The next pass rides only on proof that this
                            // commit changed the head the provider cached.
                            noteHostCheckpointCommit(
                                draft.sessionID,
                                staged?.headCommit() ?? { changed: false, previousCoverage: null },
                            );
                            requestPendingMaterialization(
                                pendingMaterializationSessions,
                                draft.sessionID,
                                "host_compaction",
                            );
                        }
                        draft.result = {
                            summary: CHECKPOINT_NOTE,
                            metadata: { keepID: undefined },
                        };
                        return;
                    }
                    if (manualAdmission)
                        throw new V2ContextRefusal(
                            "Magic Context could not admit the manual fold.",
                        );
                } catch (error) {
                    if (error instanceof V2ContextRefusal || manualAdmission) throw error;
                    nativeFoldReplay.invalidate(draft.sessionID, true);
                    sessionLog(
                        draft.sessionID,
                        `v2 host fold: legacy compaction reason=${JSON.stringify(String(error))}`,
                    );
                }
            }
            const fold = await folds.supply({
                sessionID: draft.sessionID,
                watermark,
                runningCut: running?.seq,
                // Kept lazy for the TypeScript lane: materializing writes cache state and
                // must only happen when the fold identity is actually new.
                materialize: () => {
                    const summary =
                        moduleBaseline ??
                        (running ? materialize(draft) : renderUnkeptBaseline(draft));
                    return hasFoldSummary(summary) ? summary : RAW_HISTORY_ACCOUNT;
                },
                // The host stores the note; the owner keeps the head it stands for,
                // which the checkpoint carrier serves and measures in its place.
                checkpointText: CHECKPOINT_NOTE,
                checkpointID: running?.id,
                // A request with no running row cuts nothing, so a record already
                // standing for a stored checkpoint stays: replacing it would stop
                // the next pass from serving that checkpoint as it was served.
                keepBound: running === undefined,
            });
            // A kept record may hold text other than the note; the host still
            // gets the note for a request that cuts nothing.
            const answer =
                running === undefined && boundToCheckpoint(fold) ? CHECKPOINT_NOTE : fold.submitted;
            // One line per request with the baseline it was answered from. The
            // host's rate and ours are separate facts, and only reading both
            // explains a session's checkpoint cadence. `row=none` marks a request
            // the host made before it recorded a checkpoint row (a prepared or
            // automatic compaction): that request cuts nothing and stores nothing.
            sessionLog(
                draft.sessionID,
                `v2 compaction hook: fired answered=true source=${source} row=${running ? "running" : "none"}`,
            );
            // OpenCode 2.1+ otherwise appends raw stored history as recent-context.
            // restoreAfterCheckpoint restores every row after the frozen history
            // baseline through the host cut, so no unsummarized messages
            // depend on that second copy. The own
            // undefined key overrides the host's default kept range before JSON
            // storage omits it; the native replay path above needs it as well.
            // In 2.0.22 recent is a separate host-owned result field, not hook
            // metadata. That version stores the transcript; the context hook
            // removes it only when the shared transform permits a cache rewrite.
            // A checkpoint request still over the model limit is refused before egress.
            draft.result = { summary: answer, metadata: { keepID: undefined } };
        } catch (cause) {
            if (recovery) {
                recovery.failure = getErrorMessage(cause);
                // A reload refusal normally interrupts the user's turn. The
                // queued checkpoint must fail without taking down that turn.
                if (cause instanceof V2ReloadRefusal)
                    throw new V2ContextRefusal(cause.message, { cause });
                throw cause;
            }
            if (cause instanceof V2ReloadRefusal) throw cause;
            await refuseBeforeProvider(context.session, draft.sessionID, "compaction-fold", cause);
            throw new V2ContextRefusal("Magic Context could not preserve the host checkpoint.", {
                cause,
            });
        } finally {
            openedReader?.close();
        }
    };
    await context.session.hook("compaction", async (draft) => {
        // The hidden run already holds the pool. Its marker lets later steps identify its prompt.
        // With compaction off, the host would make a model call to summarize the child
        // and lose the marker if this hook gave no result.
        const hiddenSummary = hiddenChildHook.compactionSummary(draft.sessionID, draft.agent);
        if (hiddenSummary !== undefined) {
            draft.result = { summary: hiddenSummary, metadata: { keepID: undefined } };
            return;
        }
        // Leaving `result` unset hands the request back to the host, exactly as if
        // no hook were registered.
        if (compactionOff) {
            // Native compaction bypasses the ordinary context hook. Preserve the
            // legacy list tool on this request but do not offer Curate's tool.
            removeDreamerOnlyTools(draft, [CTX_MEMORY_CURATE_TOOL_NAME]);
            return;
        }
        const recovery = hostFolds?.runningRecovery(draft.sessionID, () => {
            const reader = openStoreReader();
            try {
                return reader.latestRunningCompaction(draft.sessionID)?.id;
            } finally {
                reader.close();
            }
        });
        if (!recovery) return withPassHold(draft.sessionID, () => runCompaction(draft));
        // A queue admission is not a user turn. Refuse the checkpoint without
        // interrupting the session or sending a reload notice to the user.
        const release = holdPass();
        try {
            if (!release) throw new V2ReloadRefusal();
            await runCompaction(draft, recovery);
        } catch (error) {
            recovery.failure = getErrorMessage(error);
            throw error;
        } finally {
            release?.();
        }
    });
    // Which stored message times a pass reads. With temporal awareness on, every
    // message carries its time, as before: temporal markers render from them.
    // With it off, TypeScript mode still needs a few, as OpenCode 1 messages
    // always carry them: the saved last good request finds its anchor from the
    // latest assistant message's time (and, while that message is still
    // working, the times of the user messages after it). Only the latest
    // assistant message and the messages after it are read, and their times
    // are kept out of the content digests (see adaptPayload), so the
    // saved copy and its replay compare the same bytes whichever messages the
    // rule picked. Rust mode reads times only for temporal awareness.
    const temporalTimes = config.temporal_awareness === true;
    const anchorTimesOnly = !temporalTimes && !rustModeModuleClient;
    // Per session: the retired instruction rows (id to host `seq`) that the
    // completed checkpoint has taken over, for reclaimInstructionRows.
    const foldedInstructionIDs = new Map<string, Map<string, number>>();
    const retireInstructionMessages = async (
        sessionID: string,
        reader: V2StoreReader,
        messages: V2Message[],
        leftOut?: InstructionsLeftOut,
        /** What the checkpoint record retires, when the caller already read it. */
        known?: Awaited<ReturnType<NativeFoldReplay["instructionRetirement"]>>,
    ) => {
        const recorded =
            known ?? (await nativeFoldReplay?.instructionRetirement(sessionID, reader));
        if (!recorded) return messages;
        if (db) {
            const folded = new Map<string, number>();
            for (const id of retiredLiveInstructionIDs(db, sessionID)) {
                const seq = reader.sequenceForId(sessionID, id) ?? Infinity;
                if (recorded({ type: "system", id, seq })) folded.set(id, seq);
            }
            foldedInstructionIDs.set(sessionID, folded);
        }
        // Every restore path ends here, so a row an old checkpoint record left
        // out of a sent request stays out whichever path rebuilt this one.
        const retired = (row: { type: string; id: string; seq: number }) =>
            recorded(row) || isLeftOutInstruction(leftOut, row);
        return messages.filter((message) => {
            const id = nativeRowID(message);
            return (
                message.role !== "system" ||
                !id ||
                !retired({
                    type: "system",
                    id,
                    seq:
                        nativeRowSequence(message) ??
                        reader.sequenceForId(sessionID, id) ??
                        Infinity,
                })
            );
        });
    };
    /** The ids of the messages whose stored times this pass reads. */
    const timeIds = (messages: readonly V2Message[]): string[] => {
        if (temporalTimes)
            return messages.flatMap((message) =>
                message.role !== "system" && message.id ? [message.id] : [],
            );
        if (!anchorTimesOnly) return [];
        // From the newest message back to the latest assistant message.
        const ids: string[] = [];
        for (const message of [...messages].reverse()) {
            if (message.role !== "system" && message.id) ids.push(message.id);
            if (message.role === "assistant") break;
        }
        return ids;
    };
    /**
     * The messages a pass works on after a local host checkpoint: the covered
     * instruction rows, the stored rows from the history boundary up to the
     * checkpoint, then the host's own messages without the checkpoint. Reads
     * only, so a replay can build the same transform input the managed pass
     * builds and compare the saved copy against it.
     */
    const restoreAfterCheckpoint = async (args: {
        db: NonNullable<typeof db>;
        reader: V2StoreReader;
        draft: SessionContext;
        messages: V2Message[];
        cut: NonNullable<ReturnType<V2StoreReader["latestCompaction"]>>;
        incoming: V2Message;
        canRebuild?: true;
        onStartAtFirstRow?: (id: string) => void;
    }): Promise<V2Message[]> => {
        const { db, reader, draft, cut } = args;
        // Rust mode restores against the boundary the module itself published and
        // keeps that boundary row, because the array handed to the module has to
        // begin there — exactly where an OpenCode 1 compaction row would have made
        // the host begin it. TypeScript mode restores after its own m0 baseline.
        const moduleBoundaryID = rustModeModuleClient
            ? (getPersistedCompactionMarkerState(db, draft.sessionID)?.boundaryMessageId ?? null)
            : null;
        const moduleBoundarySeq = moduleBoundaryID
            ? reader.sequenceForId(draft.sessionID, moduleBoundaryID)
            : undefined;
        const cached = db
            .prepare(
                "SELECT cached_m0_last_baseline_end_message_id AS id, cached_m0_bytes IS NOT NULL AS hasBytes FROM session_meta WHERE session_id = ?",
            )
            .get(draft.sessionID) as { id: string | null; hasBytes: number } | null;
        // The shared first render trims through the newest summary. Use
        // that stored end even if a previous attempt committed a repair but
        // failed before writing the new baseline.
        // A read-only replay cannot render and save a fresh baseline.
        const newStart =
            args.canRebuild && !rustModeModuleClient
                ? newBaselineStartAfter(db, reader, draft.sessionID, cached, compactionOff)
                : undefined;
        const nativeFloor = await nativeFoldReplay?.restorationFloor(draft.sessionID, cut, reader, {
            allowMissingFloor: newStart !== undefined,
        });
        if (newStart !== undefined && nativeFloor === undefined) {
            const pass = contextPass.getStore();
            if (pass) pass.recoveredCheckpointID = cut.id;
        }
        const boundaryID = cached?.id ?? (nativeFloor === undefined ? newStart : undefined) ?? null;
        // Restore only rows after the cached message prefix and before the host
        // checkpoint; older rows are already present in the cached messages. The
        // first fold has no cached prefix, so it starts immediately before the
        // first retained seq instead of using an unbounded seq-zero scan.
        // A boundary on a row the host never serves by id (an instruction
        // update) stands for the nearest earlier served row. Restoring from
        // that row keeps the unserved rows after it in the raw tail, the
        // same cut the transform's trim makes, so a priced pass and the
        // defers after it restore identical rows.
        const servedBoundary = boundaryID
            ? servedBoundaryRow(reader, draft.sessionID, boundaryID, "whole")
            : null;
        const retiredInstructions =
            (await nativeFoldReplay?.instructionRetirement(draft.sessionID, reader)) ??
            (() => false);
        const floor = Math.max(
            // Summary-backed floors have already been checked against the
            // history rendered in the first two synthetic messages.
            nativeFloor ?? -Infinity,
            // A changed hidden row may have lived inside the frozen
            // prefix. Make it available to the shared-path rebuild too.
            (nativeFoldReplay?.sourceChanged(draft.sessionID) && !rustModeModuleClient
                ? (reader.earliestSequence(draft.sessionID) ?? 0) - 1
                : undefined) ??
                (moduleBoundarySeq !== undefined ? moduleBoundarySeq - 1 : undefined) ??
                servedBoundary?.seq ??
                reader.sequenceForId(draft.sessionID, boundaryID) ??
                (reader.earliestSequence(draft.sessionID) ?? 0) - 1,
        );
        if (nativeFloor === undefined && newStart === null) {
            const first = reader.page(draft.sessionID, { limit: 1 }).rows[0];
            if (first?.seq === floor + 1) args.onStartAtFirstRow?.(first.id);
            sessionLog(
                draft.sessionID,
                `v2 restore: no rendered history boundary; starting at stored row seq=${floor + 1}`,
            );
        }
        // A compartment can end inside the floor row and leave later blocks of
        // it unsummarized; the shared transform keeps such a row raw, so it is
        // restored with the rows after it, as before the checkpoint. Rust mode
        // restores from the module's own boundary row instead.
        const floorRow =
            !rustModeModuleClient && Number.isFinite(floor)
                ? reader.range(draft.sessionID, floor - 1, floor).find((row) => row.seq === floor)
                : undefined;
        const boundary =
            floorRow && hasUnsummarizedBlocks(db, reader, draft.sessionID, floorRow.id)
                ? floor - 1
                : floor;
        if (moduleBoundarySeq !== undefined)
            sessionLog(
                draft.sessionID,
                `v2 restore: from the module boundary ${moduleBoundaryID} to the host checkpoint`,
            );
        const present = new Set(args.messages.map((message) => message.id));
        const cutOff = cutOffRenderer(() => db, draft.sessionID);
        const originNotes = restoreSessionOriginNotes(() => db, draft.sessionID);
        const restored = restoredRows
            .rows(reader, draft.sessionID, boundary, cut.seq)
            .filter((row) => !retiredInstructions(row))
            .filter((row) => !present.has(row.id))
            .flatMap((row) =>
                originNotes(
                    restoreRow(
                        row,
                        draft.model,
                        readerRestoreMedia(
                            reader,
                            (detail) =>
                                sessionLog(draft.sessionID, unavailableAttachmentLog(detail)),
                            { deferAssets: true },
                        ),
                        cutOff(row),
                    ).map((message) =>
                        row.type === "system" ? markInstructionRowSource(message, row) : message,
                    ),
                ),
            );
        // The cutoff must be the actual covered store row, not a fallback or a
        // partly summarized row that had to be restored along with its suffix.
        const pass = contextPass.getStore();
        if (
            args.canRebuild &&
            pass?.sessionID === draft.sessionID &&
            floorRow &&
            floorRow.id === boundaryID &&
            boundary === floorRow.seq &&
            boundary < cut.seq
        )
            pass.restoredAfterSummaryId = floorRow.id;
        return [
            // Instruction rows the history boundary covers come first,
            // in store order; the transform decides whether they are
            // served. Rust mode's module owns its own boundary.
            ...(rustModeModuleClient
                ? []
                : coveredInstructionRows(
                      reader,
                      draft.sessionID,
                      Math.min(boundary, cut.seq),
                      draft.model,
                      retiredInstructions,
                  )),
            ...restored,
            ...args.messages.filter((message) => message !== args.incoming),
        ];
    };
    const restoreAdmittedCheckpoint = async (
        draft: SessionContext,
        messages: readonly V2Message[],
        incoming: V2Message,
        restored: readonly V2Message[],
        reader: V2StoreReader,
        coveredThrough: number | undefined,
    ): Promise<V2Message[]> => {
        const merged = restoreNativeCheckpointInput(
            messages,
            incoming,
            restored,
            reader,
            draft.sessionID,
        );
        if (coveredThrough === undefined) return merged;
        const present = new Set(merged.map(nativeRowID));
        const retired = await nativeFoldReplay?.admittedInstructionRetirement(
            draft.sessionID,
            reader,
        );
        return [
            ...coveredInstructionRows(
                reader,
                draft.sessionID,
                coveredThrough,
                draft.model,
                (row) => present.has(row.id) || retired?.(row) === true,
            ),
            ...merged,
        ];
    };
    // Construct retained callbacks outside the request scope. Even callbacks that
    // only read instance state can keep a shared closure environment alive, along
    // with replay helpers that hold the request's messages and attachments.
    const checkpointPassPermissions = new Map<string, boolean>();
    const checkpointInputEstimates = new Map<
        string,
        { tokens: number; pressureTokens: number; hostAddedTokens?: number }
    >();
    const admissionRebuildPasses = new Set<string>();
    const initializeTransform = (database: NonNullable<typeof db>) =>
        (transform ??= createTransform({
            ...createV2TransformFeatureDeps(
                config,
                compactionOff,
                directory,
                embeddings.ensureRegistered,
            ),
            cacheTtlConfig: config.cache_ttl,
            cacheTtlConfigured: config.cacheTtlConfigured,
            sampleCacheTtlConfig: () => liveConfigReader.poll().effective,
            db: database,
            trackLastGoodForDispose: true,
            tagger,
            ...createV2ThresholdDeps(config),
            contextUsageMap: usage,
            hostProjectBindingNotice: (sessionID, message) => {
                pushLiveNotification("toast", { message, variant: "warning" }, sessionID);
            },
            hostInputEstimate: (sessionID) => checkpointInputEstimates.get(sessionID),
            restoredAfterSummaryBoundary: (sessionID) => {
                const pass = contextPass.getStore();
                return pass?.sessionID === sessionID ? pass.restoredAfterSummaryId : undefined;
            },
            onPassPermission: (sessionID, permission, commitHostShapeRepair) => {
                checkpointPassPermissions.set(sessionID, permission);
                const pass = contextPass.getStore();
                if (pass) pass.commitHostShapeRepair = commitHostShapeRepair;
            },
            onHistoryPublished: considerPublishedHostFold,
            reclaimHostRows: (sessionID, messages, permitted, covered) => {
                const pass = contextPass.getStore();
                if (pass) pass.legacyCoveredReclaimPermitted = permitted;
                return joinReclaims(
                    reclaimInstructionRows(
                        database,
                        sessionID,
                        messages,
                        permitted,
                        foldedInstructionIDs.get(sessionID),
                        covered,
                        pass?.checkpointSequence,
                        pass?.checkpointCoveredThrough,
                        pass?.localCheckpointSequence,
                    ),
                    reclaimCutOffRows(database, sessionID, messages, permitted, hostLeavesOut),
                );
            },
            compactionOff,
            // OpenCode 2 reads `session_message`, which numbers the same
            // conversation differently from the v1 tables a converted store
            // still carries.
            storeGeneration: "v2",
            // The host stores copied `§N§` notation unchanged (no hook runs before
            // it writes a finished reply), so assistant text restored from a saved
            // source copy gets the same strip `adaptPayload` gives the live text.
            normalizeRestoredAssistantText: (text, providerID) =>
                stripCopiedTagNotation(text, providerID === "anthropic"),
            refreshSourceContents: (sessionID) =>
                nativeFoldReplay?.needsHeadRebuild(sessionID) ?? false,
            // OpenCode 2 owns its native checkpoints; this adapter never writes the
            // OpenCode 1 synthetic marker rows that the shared off-transition deletes.
            hostCleanupCompactionMarkers: () => ({
                verified: true,
                removedLineages: 0,
                removedRows: 0,
                retainedLineages: 0,
            }),
            protectedTokens: config.protected_tokens,
            protectedTokenTierOverrides: getProtectedTokensTierOverrides(config),
            liveModelBySession: liveModels,
            getToolSetHash: (sessionId) => {
                const model = liveModels.get(sessionId);
                if (!model) return "";
                return getCurrentToolSetHash(
                    model.providerID,
                    model.modelID,
                    agents.get(sessionId),
                    sessionId,
                );
            },
            getToolDefinitionsHash: (sessionId) => toolDefinitionsHashes.get(sessionId),
            getRequestToolsFingerprint: (sessionId) => requestToolsFingerprints.get(sessionId),
            channel1StateBySession: channel1,
            historyRefreshSessions,
            pendingMaterializationSessions,
            lastHeuristicsTurnId,
            commitSeenLastPass,
            variantBySession: variants,
            keepReasoningTokens: config.keep_reasoning_tokens,
            directory,
            sessionDirectoryBySession: sessionDirectories,
            projectPath: resolveProjectIdentityForSession(directory, config.allow_home_project),
            getHistorianChunkTokens: () => sampleHistorian().chunkTokens,
            getFallbackModelId: (sessionID) => {
                const model = liveModels.get(sessionID);
                return model ? `${model.providerID}/${model.modelID}` : undefined;
            },
            maybeAutoEmbedSession: createV2AutoEmbedSession(
                {
                    db: database,
                    resolveDirectory: (sessionID) => sessionDirectories.get(sessionID) ?? directory,
                    allowHomeProject: config.allow_home_project,
                    recompProgressBySession: new Map(),
                },
                embeddings.ensureRegistered,
            ),
            hiddenCompletionExecutor,
            isHistorianInstanceDisposed: isDisposed,
            historianDisposalSignal: shutdownSignal,
            historianRunnable:
                !compactionOff &&
                hiddenCompletionExecutor !== undefined &&
                config.historian?.disable !== true,
            historianModel: historianModels.primary,
            historianContextLimit: sampleHistorian().contextLimit,
            fallbackModels: historianModels.fallbacks,
            resolveHistorianRun: sampleHistorian,
            language: config.language,
            historianTimeoutMs: config.historian_timeout_ms,
            // Raw config on purpose: absent means the user configured no
            // output cap, and the hidden carrier only puts a cap on the wire
            // when one was configured. The producer-window arithmetic applies
            // its own default, so no fallback belongs here.
            historianMaxOutputTokens: config.historian?.maxTokens,
            historianTwoPass: config.historian?.two_pass,
            historianExpandTools: config.historian?.expand_tools,
            historianRunner: config.historian?.runner,
            historianHostRunnerEnabled: config.historian?.host_runner?.enabled,
            // TypeScript mode folds on the host's own compaction rows, so its marker
            // carrier stays inert. Rust mode has no such row to write: the module's
            // materialized boundary is recorded in the marker columns instead, and
            // the compaction hook above answers the host from it.
            compactionMarkerStrategy: rustModeModuleClient
                ? createV2RustCompactionMarkerStrategy((sessionID, endMessageID) => {
                      const reader = openStoreReader();
                      try {
                          return resolveV2BoundaryUserMessage(reader, sessionID, endMessageID);
                      } finally {
                          reader.close();
                      }
                  })
                : v2CompactionMarkerStrategy,
            transformMode: config.transform_mode,
            rustModeModuleClient,
            rustModeProjectRoot: directory,
            rustMemorySyncRequestedSessions,
            // OpenCode 1 puts this on the host's toast surface through its SDK
            // client. This host exposes no such client to a plugin, so it goes
            // out on the notification socket the TUI already reads — the same
            // carrier a finished dream reports on. Without it a parked module
            // is invisible: the session keeps answering from the last good
            // output and nothing says why it stopped moving.
            onRustModeParked: (sessionId, message) =>
                pushNotification(
                    "toast",
                    {
                        message: `Rust Magic Context paused: ${message}`,
                        variant: "warning",
                    },
                    sessionId,
                ),
            promptSurface: config.prompt_surface,
            promptSurfaceRuntime,
            onRustEngineReconnectRefusal: (refusal) => rustRefusalRecovery?.arm(refusal),
            ...createHostSeams(context, readAllForConversion, pagedRead, liveModels),
        }));
    const runManagedContext = async (
        draft: SessionContext,
        pass: V2ContextPass,
        previousRecovery: RecoveredInstructions | undefined,
        refusalPass?: ProviderRefusalPass,
    ): Promise<"managed" | "skipped"> => {
        // A dreamer that was off at boot and has since been turned on in the
        // config starts here; startDreamer stays a no-op while it is off.
        if (dreamTrigger === undefined && hiddenCompletionExecutor !== undefined)
            dreamTrigger = startDreamer(hiddenCompletionExecutor);
        removeDreamerOnlyTools(draft);
        // A deletion that races an in-flight pass must not let that pass rebuild
        // the state just cleared by the one deletion event.
        if (deletedSessions.has(draft.sessionID)) return "skipped";
        const systemAtEntry = structuredClone(draft.system);
        const slotAtEntry = getSlot(draft.sessionID);
        // The host checkpoint message this pass's transform input was restored
        // from (null when there is none), known once that input has been built.
        // A saved request replays only for the checkpoint it was built after.
        let checkpointAtEntry: V2Message | null | undefined;
        // Set when a replay is served: the checkpoint head saved with it.
        let replayHead: V2LkgCheckpointHead | null | undefined;
        const hostInput = (): V2LkgHostInput | undefined =>
            checkpointAtEntry === undefined
                ? undefined
                : { system: systemAtEntry, checkpoint: checkpointAtEntry };
        const restoreLkgSystem = () => {
            retirePendingSystemPromptDelivery(draft.sessionID);
            const input = hostInput();
            const restored =
                input &&
                lkgSystems.restore(draft.sessionID, getSlot(draft.sessionID), input, draft.system);
            if (!restored) {
                sessionLog(draft.sessionID, "lkg_system_state_mismatch");
                throw new Error("LKG system identity is unavailable or changed");
            }
            replayHead = restored.head;
            pass.commitHostShapeRepair = undefined;
        };
        const isMagicContextSynthetic = (id: string) =>
            isAdmittedSynthetic(context, draft.sessionID, id);
        const readSyntheticProvenance = async (
            reader: V2StoreReader,
            messages: readonly V2Message[],
        ): Promise<Set<string>> => {
            // Native synthetic rows are automation regardless of who sent them. A
            // pending send not yet in the store still needs Magic Context admission.
            const stored = reader.syntheticMessageIDs(draft.sessionID);
            const candidates = syntheticCandidates(context, draft.sessionID, new Set(stored));
            for (const { id } of messages) {
                if (
                    id &&
                    !stored.has(id) &&
                    candidates.has(id) &&
                    (await isMagicContextSynthetic(id))
                )
                    stored.add(id);
            }
            return stored;
        };
        const newest = draft.messages.at(-1);
        const wakeNotice =
            newest?.id &&
            hasStorageNoticeShape(newest) &&
            (await isMagicContextSynthetic(newest.id))
                ? newest.id
                : undefined;
        try {
            await dropRequestStorageNotices(draft);
        } catch (error) {
            if (!wakeNotice) throw error;
            sessionLog(
                draft.sessionID,
                "v2 storage notice step refused: request notice lookup failed",
                error,
            );
            await refuseBeforeProvider(context.session, draft.sessionID, "storage-notice-turn");
            return "skipped";
        }
        // An idle storage wake needs no model response. If the idle check raced
        // a live turn, a tool result or new prompt may need this step instead.
        if (wakeNotice) {
            if (shouldRefuseStorageNoticeStep(draft, wakeNotice)) {
                await refuseBeforeProvider(context.session, draft.sessionID, "storage-notice-turn");
                return "skipped";
            }
            pass.storageNoticeWake = true;
        }
        // The host's messages as this pass received them. A replay rebuilds the
        // transform input from these, never from a draft a failed pass reshaped.
        const hostMessagesAtEntry = [...draft.messages];
        // Retries share one timing snapshot. Across passes, settled rows reuse
        // their times only after a current membership and revision check.
        const cachedTimes = messageTimesCache.pass(draft.sessionID);
        const readTimes = (reader: V2StoreReader, messages: readonly V2Message[]) => {
            return cachedTimes(reader, timeIds(messages));
        };
        liveModels.set(draft.sessionID, {
            providerID: draft.model.providerID,
            modelID: draft.model.id,
        });
        // Keep the outgoing model even when a provider transport has no HTTP hook.
        overflowRecovery.begin({ sessionID: draft.sessionID, kind: "primary", model: draft.model });
        variants.set(draft.sessionID, draft.model.variant);
        if (!modelLimitCacheWarm())
            void withoutSqliteTransformPass(() => warmModelLimitCacheFromCatalog(context));
        if (applyImageBudget && !compactionOff && !imageBudgetModels.get(fitModelKey(draft)))
            await withoutSqliteTransformPass(() => prepareFitCatalog(draft));
        // Keep this pass's row in a local, never in shared state: two passes of one
        // session can overlap (an interrupt followed by a new request), and neither
        // may size its request with the other's catalog read.
        const keptImageBudget: KeptImageBudgetRow | undefined = (() => {
            const key = fitModelKey(draft);
            const model = imageBudgetModels.get(key);
            return model ? { key, model } : undefined;
        })();
        agents.set(draft.sessionID, draft.agent);
        // Per-model descriptions are applied to this request's draft only.
        // `context.tool.transform` must never be called from here: the host keeps
        // every registration for the life of the process, so one call per pass
        // grows host state without bound and a light-preset session's shortened
        // descriptions become the baseline every later request (any session,
        // any model) starts from. Registration happens once, in tools.ts.
        applyV2PromptSurfaceTools(
            draft,
            promptSurfaceRuntime,
            config.prompt_surface,
            // A disabled dreamer cannot evaluate smart notes, so ctx_note loses
            // its smart-note text exactly as with smart_notes.enabled=false.
            isSmartNoteSurfaceAvailable(config),
        );
        const admissionDb = db ?? storage.current();
        const replayFits =
            (
                mapped: ReturnType<typeof adaptPayload>,
            ): NonNullable<Parameters<typeof tryMessagesTransformLkgReplay>[0]["replayFits"]> =>
            (messages) => {
                // Fit the replay with the current tools and its paired system.
                // Look up that system using the host input captured at entry:
                // draft.system may already include Magic Context's guidance.
                const system: SessionContext["system"] = [];
                const input = hostInput();
                if (!admissionDb || !draft.tools || !input) return false;
                const restored = lkgSystems.restore(
                    draft.sessionID,
                    getSlot(draft.sessionID),
                    input,
                    system,
                );
                if (!restored) return false;
                const limit = lkgReplayLimit({
                    db: admissionDb,
                    sessionId: draft.sessionID,
                    model: {
                        providerID: draft.model.providerID,
                        modelID: draft.model.id,
                    },
                    modelKey: `${draft.model.providerID}/${draft.model.id}`,
                });
                if (limit === undefined) return false;
                if (applyImageBudget) {
                    const sizingDraft = renderCheckpointForSizing(
                        { ...draft, system },
                        mapped.render(false, messages),
                        restored.head,
                    );
                    const sizing = requestSizingInput(
                        sizingDraft,
                        budgetedDraft(sizingDraft, keptImageBudget).messages,
                    );
                    return (
                        measureLkgReplay({
                            messages: sizing.messages,
                            limit,
                            estimate: () => estimateFinalWireInputTokens(sizing),
                        }).fit === "under"
                    );
                }
                let toolDefinitionTokens = 0;
                for (const tool of Object.values(draft.tools)) {
                    if (!tool || typeof tool.description !== "string" || !tool.input) return false;
                    const schema = JSON.stringify(tool.input);
                    if (!schema) return false;
                    toolDefinitionTokens +=
                        estimateTokens(tool.description) + estimateTokens(schema);
                }
                return (
                    measureLkgReplay({
                        messages,
                        limit,
                        estimate: () =>
                            estimateFinalWireInputTokens({
                                messages,
                                toolDefinitionTokens,
                                systemPromptTokens: estimateTokens(JSON.stringify(system)),
                                providerID: draft.model.providerID,
                                modelID: draft.model.id,
                                agentName: draft.agent,
                            }),
                    }).fit === "under"
                );
            };
        /**
         * The transform input this pass would build from the host's messages,
         * built without writing anything, for a replay that runs before the
         * pass got that far or after it failed. In TypeScript mode it is the
         * input the transform saves its copy from: the rows restored after a
         * local host checkpoint, the stored message times and the native
         * synthetic marks, exactly as the managed pass below builds them.
         * Rust mode keeps the host's messages unchanged, as before. Undefined
         * when no replay can match (the store is unreadable, the checkpoint is
         * missing from the draft, or its native provenance cannot be proved).
         */
        const buildReplayInput = async (): Promise<
            { draft: SessionContext; mapped: ReturnType<typeof adaptPayload> } | undefined
        > => {
            let messages = [...hostMessagesAtEntry];
            let syntheticIDs: Set<string> | undefined;
            let times: ReturnType<V2StoreReader["messageTimes"]> | undefined;
            try {
                const reader = openStoreReader();
                try {
                    const cut = reader.latestCompaction(draft.sessionID);
                    const localCut = cut && isLocalCheckpoint(cut) ? cut : undefined;
                    const incoming =
                        localCut && messages.find((message) => message.id === localCut.id);
                    if (localCut && !incoming) return undefined;
                    noteCheckpointWithoutTail(draft.sessionID, localCut, incoming, messages.length);
                    checkpointAtEntry = incoming || null;
                    // A replay serves the tool list a healthy pass would serve: in a
                    // subagent session that is without the primary-only tools, which
                    // the pass removes only after writer admission. Read without
                    // writing; while the session's mode is not stored yet, no replay.
                    const modeDb = db ?? storage.current();
                    const subagent = modeDb
                        ? storedSubagentMode(modeDb, draft.sessionID)
                        : undefined;
                    if (subagent === undefined) return undefined;
                    if (subagent) removePrimaryOnlyTools(draft.tools);
                    if (!rustModeModuleClient) {
                        syntheticIDs = await readSyntheticProvenance(reader, messages);
                        const replayDb = db ?? storage.current();
                        // Compaction on only, as in the managed pass below: with
                        // it off nothing is restored after a host checkpoint, and
                        // Magic Context never resends its last successfully served
                        // request in that mode, so this path isn't reached.
                        let leftOut: InstructionsLeftOut | undefined;
                        if (!compactionOff && localCut && incoming && replayDb) {
                            const admission = nativeFoldReplay
                                ? await nativeFoldReplay.replayAdmission(
                                      draft.sessionID,
                                      localCut,
                                      reader,
                                  )
                                : "legacy";
                            if (admission === undefined) return undefined;
                            if (admission === "native" && nativeFoldReplay) {
                                const restored = await nativeFoldReplay.projectReplay({
                                    sessionID: draft.sessionID,
                                    cut: localCut,
                                    model: draft.model,
                                    reader,
                                    bounded: true,
                                });
                                if (!restored) return undefined;
                                const legacy = await nativeFoldReplay.leftOutForPass(
                                    draft.sessionID,
                                    localCut,
                                    reader,
                                    "native",
                                );
                                leftOut = legacy?.leftOut;
                                messages = await restoreAdmittedCheckpoint(
                                    draft,
                                    messages,
                                    incoming,
                                    restored,
                                    reader,
                                    legacy?.restoreCoveredThrough ??
                                        (await nativeFoldReplay.coveredInstructionReclaimBoundary(
                                            draft.sessionID,
                                            localCut,
                                            reader,
                                        )),
                                );
                            } else {
                                messages = await restoreAfterCheckpoint({
                                    db: replayDb,
                                    reader,
                                    draft,
                                    messages,
                                    cut: localCut,
                                    incoming,
                                });
                                leftOut = (
                                    await nativeFoldReplay?.leftOutForPass(
                                        draft.sessionID,
                                        localCut,
                                        reader,
                                        "fallback",
                                    )
                                )?.leftOut;
                            }
                        } else if (localCut) return undefined;
                        messages = await retireInstructionMessages(
                            draft.sessionID,
                            reader,
                            messages,
                            leftOut,
                        );
                        times = readTimes(reader, messages);
                    }
                } finally {
                    reader.close();
                }
            } catch (error) {
                sessionLog(draft.sessionID, "lkg replay input unavailable", error);
                return undefined;
            }
            const replayDraft = { ...draft, messages };
            const cutOffNotes = takeCutOffNotes(messages);
            return {
                draft: replayDraft,
                mapped: adaptPayload(
                    replayDraft,
                    syntheticIDs,
                    times,
                    anchorTimesOnly,
                    undefined,
                    cutOffNotes,
                ),
            };
        };
        /** Serve a replay committed to a draft copy, with its saved checkpoint head. */
        const adoptReplay = (replayed: SessionContext) => {
            if (replayed !== draft)
                draft.messages.splice(0, draft.messages.length, ...replayed.messages);
            if (replayHead) applyCheckpointHead(draft, replayHead);
        };
        try {
            const storageExempt = () => shouldBypassFailClosedBlock({ agent: draft.agent });
            if (failClosed.isArmed())
                await failClosed.enforce({
                    blockingEnabled: failClosedBlockingEnabled,
                    exempt: storageExempt(),
                    tryReopen: tryReopenStorage,
                });
            // Check writer admission before best-effort setup writers can each spend
            // their own busy timeout. No transform callback runs in this transaction.
            if (!compactionOff && admissionDb)
                await withAsyncPrivilegedWriter(admissionDb, () => undefined, {
                    beforeRetry: async (error) => {
                        const input = await buildReplayInput();
                        if (!input) return;
                        // This replay can return without entering the wrapper,
                        // so it checks the fence before adopting saved bytes.
                        if (failClosedBlockingEnabled && !storageExempt() && !openDatabase()) {
                            const fence = getSchemaFenceRejection();
                            if (fence) {
                                failClosed.arm({ kind: "schema_fence", ...fence });
                                await failClosed.enforce({ blockingEnabled: true, exempt: false });
                            }
                        }
                        const { mapped } = input;
                        if (
                            tryMessagesTransformLkgReplay({
                                output: mapped as unknown as Parameters<
                                    ReturnType<typeof createMessagesTransformHandler>
                                >[1],
                                sessionId: draft.sessionID,
                                error,
                                agent: draft.agent,
                                rust: transform?.getRustReplayParticipant() ?? undefined,
                                replayFits: replayFits(mapped),
                                replayFitIncludesHostChanges: applyImageBudget,
                                onLkgReplay: restoreLkgSystem,
                            })
                        ) {
                            mapped.commit();
                            adoptReplay(input.draft);
                            throw new V2LkgAdmissionReplay();
                        }
                    },
                });
            // Hidden maintenance carriers returned above with their explicit
            // allow-lists. Only this request's map changes, never registrations
            // or the primary session's cached tool definitions.
            if (admissionDb) hideSubagentTools(draft, admissionDb);
            recordV2ToolDefinitions(draft);
            toolDefinitionsHashes.set(draft.sessionID, v2ToolDefinitionsHash(draft.tools));
            // Only a prefix-bound model's signed thinking is bound to the tools.
            if (isPrefixBoundThinkingModel(draft.model.providerID, draft.model.id))
                requestToolsFingerprints.set(
                    draft.sessionID,
                    v2DraftRequestToolsFingerprint(draft),
                );
            else requestToolsFingerprints.delete(draft.sessionID);
            // Only a failure to read or record usage refuses here. A high reading is
            // left to the transform below: its force band and emergency path are what
            // reduce an over-limit session, and refusing ahead of them would refuse
            // the same stored reading again on every later turn.
            const unsafeUsage = await recordUsage(draft, true);
            checkPoolDrain();
            if (unsafeUsage && !compactionOff) {
                const storageReason = storage.current() ? null : storage.reason();
                if (storageReason) {
                    if (failClosedBlockingEnabled && !storageExempt())
                        await refuseUnavailableStorage(draft.sessionID, storageReason);
                    return "skipped";
                }
                await refuseBeforeProvider(context.session, draft.sessionID, "usage-unavailable");
                return "skipped";
            }
            if (!db) return "skipped";
            if (!storageOpenedAtBoot && !storageRecoveryAnnounced) {
                storageRecoveryAnnounced = true;
                const recovered = await recoverHiddenWork(db);
                const message = formatStorageRecoveryNotice(recovered);
                log(`[magic-context] v2 storage recovered: ${message}`);
                pushNotification("toast", { message, variant: "info" }, draft.sessionID);
                storeStorageNotice(draft.sessionID, message, "recovery");
            }
            // TypeScript mode only: in Rust mode the module owns the session's
            // history and this state is not what it serves.
            if (!rustModeModuleClient && !compactionOff) inheritForkState(db, draft.sessionID);
            // OpenCode 2 exposes system and message transformation through one
            // context hook, with the system handler running first below. Rebase
            // before it so a converted session initializes the new host's prompt
            // hash instead of comparing against the previous host and arming a
            // redundant follow-up fold. The shared transform sees the new stamp
            // later in this pass and treats its own rebase call as a no-op.
            // The first request of a long session last served by OpenCode 1 does
            // real work here; the async form lets the host keep serving (Stop,
            // health checks) meanwhile, and this pass still waits for the
            // commit before it builds anything.
            try {
                await rebaseSessionCoordinatesAsync({
                    db,
                    sessionId: draft.sessionID,
                    generation: "v2",
                    readMessages: readAllForConversion,
                    readMessagePages: (sessionID) =>
                        readV2RawMessagePagesForConversion(openStoreReader, sessionID),
                });
            } catch (error) {
                sessionLog(
                    draft.sessionID,
                    "store projection rebase failed before system prompt (retrying in transform):",
                    error,
                );
            }
            checkPoolDrain();
            systemPrompt ??= createSystemPromptHashHandler({
                db,
                dreamerEnabled: config.dreamer !== undefined && !config.dreamer.disable,
                smartNotesEnabled: config.smart_notes.enabled,
                memoryEnabled:
                    config.memory.enabled &&
                    !!resolveProjectIdentityForSession(directory, config.allow_home_project),
                language: config.language,
                promptSurface: config.prompt_surface,
                promptSurfaceRuntime,
                systemPromptRefreshSessions,
                historyRefreshSessions,
                pendingMaterializationSessions,
                lastHeuristicsTurnId,
                injectionEnabled: config.system_prompt_injection.enabled,
                injectionSkipSignatures: config.system_prompt_injection.skip_signatures,
            });
            let responseAfterSequence: number | undefined;
            try {
                const responseReader = openStoreReader();
                try {
                    responseAfterSequence = responseReader.latestSequence(draft.sessionID);
                } finally {
                    responseReader.close();
                }
            } catch (error) {
                sessionLog(
                    draft.sessionID,
                    "v2 response boundary unavailable; no system delivery acknowledgement",
                    error,
                );
            }
            beginV2LkgRequest(
                draft.sessionID,
                `${draft.model.providerID}/${draft.model.id}`,
                latestLkgResponseIds.get(draft.sessionID),
                responseAfterSequence,
            );
            await applyV2SystemPrompt(systemPrompt, draft);
            checkPoolDrain();
            await preloadTokenizer();
            checkPoolDrain();
            passDuties ??= createChatMessageHook({
                db,
                liveModelBySession: liveModels,
                variantBySession: variants,
                agentBySession: agents,
                historyRefreshSessions,
                pendingMaterializationSessions,
                lastHeuristicsTurnId,
                systemPromptRefreshSessions,
                cacheTtlConfig: config.cache_ttl,
            });
            await passDuties({
                sessionID: draft.sessionID,
                agent: draft.agent,
                variant: draft.model.variant,
                model: { providerID: draft.model.providerID, modelID: draft.model.id },
            });
            await cacheV2SessionDirectory(context.session, draft.sessionID, sessionDirectories);
            checkPoolDrain();
            // Background historian reads outlive the context callback. Keep its source
            // registered until plugin disposal, rather than falling back to the v1 store.
            prepareHistorySession(draft.sessionID);
            transform = initializeTransform(db);
            let syntheticIDs: Set<string>;
            let messageTimes: ReturnType<V2StoreReader["messageTimes"]> | undefined;
            let instructionRows: ReadonlyMap<string, SupersessionRow> = new Map();
            let legacyInstructions:
                | Awaited<ReturnType<NativeFoldReplay["leftOutForPass"]>>
                | undefined;
            // A committed revert's lowering that could not be saved is tried
            // again before anything reads the stored value.
            retryRetiredInstructionLowering(db, draft.sessionID);
            if (!rustModeModuleClient && !compactionOff)
                resumeHostCheckpointRide(db, draft.sessionID);
            const reader = openStoreReader();
            let checkpoint: SessionContext["messages"][number] | undefined;
            let submitted: string | undefined;
            // The head Magic Context recorded for a checkpoint that stores the note.
            let recordedHead: string | undefined;
            let legacyCarrier: ServedLegacyCarrier | undefined;
            let upgradeCheckpointSequence: number | undefined;
            let restoredFirstRow: string | undefined;
            // The identity of the host database file this pass's reader read
            // the draft from, kept as a string so it outlives the reader. The
            // optional capture compares it with its own reader. It is set
            // whenever native fold replay is on; any throw before it ends the pass.
            let draftSourceIdentity: string | undefined;
            try {
                syntheticIDs = await readSyntheticProvenance(reader, draft.messages);
                const cut = reader.latestCompaction(draft.sessionID);
                if (!rustModeModuleClient) {
                    pass.checkpointSequence = cut?.seq;
                    pass.localCheckpointSequence =
                        cut && isLocalCheckpoint(cut) ? cut.seq : undefined;
                }
                if (nativeFoldReplay)
                    draftSourceIdentity = await nativeFoldReplay.observeSource(
                        draft.sessionID,
                        reader,
                    );
                // Before anything restores or trims against the history boundary,
                // make sure the host store still has it. Only TypeScript mode keeps
                // its boundary in the compartments this checks; Rust mode's module
                // owns its own.
                const boundaryRepair =
                    !rustModeModuleClient && db && !compactionOff
                        ? (revertMessageCleanup.retireProvenHistory(db, draft.sessionID, reader) ??
                          checkHistoryBoundary(db, reader, draft.sessionID))
                        : undefined;
                if (
                    boundaryRepair?.kind === "repaired" ||
                    boundaryRepair?.kind === "baseline-reset"
                ) {
                    historyRefreshSessions.add(draft.sessionID);
                    requestPendingMaterialization(
                        pendingMaterializationSessions,
                        draft.sessionID,
                        "boundary_repair",
                    );
                }
                // Provider-native windows have already been selected by the host for
                // this model. They need not carry the checkpoint id and must not be
                // replaced with locally reconstructed history.
                const localCut = cut && isLocalCheckpoint(cut) ? cut : undefined;
                const incoming =
                    localCut && draft.messages.find((message) => message.id === localCut.id);
                noteCheckpointWithoutTail(
                    draft.sessionID,
                    localCut,
                    incoming,
                    draft.messages.length,
                );
                // With compaction off nothing is restored after a host checkpoint,
                // so the draft needs no checkpoint to restore against.
                if (!compactionOff && localCut && !incoming)
                    throw new Error("The host checkpoint disappeared from the context draft");
                checkpointAtEntry = incoming || null;
                if (localCut && nativeFoldReplay) {
                    await nativeFoldReplay.prepareLegacyUpgrade({
                        draft,
                        cut: localCut,
                        reader,
                    });
                    const carrier = await nativeFoldReplay.checkpointForReplay(
                        draft.sessionID,
                        reader,
                    );
                    if (carrier) {
                        const identity = await folds.observe({
                            sessionID: draft.sessionID,
                            cutSeq: carrier.row.seq,
                            summary: carrier.submitted,
                            rendered: carrier.rendered,
                            onHard: () => {
                                historyRefreshSessions.add(draft.sessionID);
                                requestPendingMaterialization(
                                    pendingMaterializationSessions,
                                    draft.sessionID,
                                    "host_compaction",
                                );
                            },
                        });
                        const stored = identity.renderedSummary ?? carrier.submitted;
                        if (servableCarrier(stored, identity.head)) {
                            checkpoint = structuredClone(identity.rendered ?? carrier.rendered);
                            submitted = stored;
                            recordedHead = identity.head;
                            upgradeCheckpointSequence = carrier.row.seq;
                        }
                    }
                }
                let nativeRestored = localCut
                    ? nativeFoldReplay?.legacyUpgradeInput(draft.sessionID, draft.model)
                    : undefined;
                let nativeRestoredAfterSummaryId: string | undefined;
                // Validate fold provenance before the cache path or its raw-row
                // fallback can invisibly replace the checkpoint. Without a valid
                // local admission, use ordinary managed-history reconstruction instead.
                if (
                    nativeRestored === undefined &&
                    cut &&
                    nativeFoldReplay &&
                    draftSourceIdentity !== undefined &&
                    (await nativeFoldReplay.admits(draft.sessionID, cut, reader))
                ) {
                    // `cut` came from this pass's reader; both restores read only
                    // from that same file.
                    const passSource = draftSourceIdentity;
                    const onRestoredAfterSummary = (id: string) => {
                        nativeRestoredAfterSummaryId = id;
                    };
                    try {
                        nativeRestored = await nativeFoldReplay.restore(
                            draft.sessionID,
                            cut,
                            `${draft.model.providerID}/${draft.model.id}`,
                            passSource,
                            { bounded: !rustModeModuleClient, onRestoredAfterSummary },
                        );
                    } catch (error) {
                        nativeFoldReplay.invalidate(draft.sessionID, true);
                        sessionLog(
                            draft.sessionID,
                            "v2 host fold: cache unavailable; restoring host rows",
                            error,
                        );
                        nativeRestored = await nativeFoldReplay.restoreRead(
                            draft.sessionID,
                            cut,
                            draft.model,
                            passSource,
                            onRestoredAfterSummary,
                        );
                    }
                    if (nativeRestored) pass.nativeReplayCheckpointID = cut.id;
                }
                if (cut && nativeFoldReplay?.sourceChanged(draft.sessionID)) {
                    // Durable provenance no longer matches the host's pre-checkpoint
                    // rows. Its cached raw prefix is obsolete even with no compartments.
                    // Expire it rather than render here: first_render must execute
                    // in the shared transform and open its normal mutation/drain gate.
                    if (
                        db &&
                        !rustModeModuleClient &&
                        nativeFoldReplay.needsHeadRebuild(draft.sessionID)
                    )
                        clearCachedM0(db, draft.sessionID);
                    if (nativeFoldReplay.needsHeadRebuild(draft.sessionID))
                        restoredRows.forget(draft.sessionID);
                    // A host edit or revert changed the restored history, so the
                    // ordinary transform may rebuild the history head (the
                    // <session-history> block in the first head message). Each rebuild
                    // changes the request prefix and invalidates the provider's prompt
                    // cache, so pending operations (queued drops and heuristic
                    // cleanup) are flagged to apply in that same pass rather than
                    // causing a second cache rebuild later.
                    historyRefreshSessions.add(draft.sessionID);
                    requestPendingMaterialization(
                        pendingMaterializationSessions,
                        draft.sessionID,
                        "host_history_change",
                    );
                }
                if (!rustModeModuleClient && cut)
                    pass.checkpointCoveredThrough =
                        await nativeFoldReplay?.coveredInstructionReclaimBoundary(
                            draft.sessionID,
                            cut,
                            reader,
                        );
                if (cut && incoming && nativeRestored) {
                    pass.restoredAfterSummaryId = nativeRestoredAfterSummaryId;
                    if (!rustModeModuleClient) {
                        legacyInstructions = await nativeFoldReplay?.leftOutForPass(
                            draft.sessionID,
                            cut,
                            reader,
                            "native",
                        );
                        pass.checkpointCoveredThrough ??= legacyInstructions?.restoreCoveredThrough;
                    }
                    draft.messages.splice(
                        0,
                        draft.messages.length,
                        ...(await restoreAdmittedCheckpoint(
                            draft,
                            draft.messages,
                            incoming,
                            nativeRestored,
                            reader,
                            pass.checkpointCoveredThrough,
                        )),
                    );
                } else if (!compactionOff && localCut && cut && incoming) {
                    // Compaction on only. With it off the host owns the window:
                    // its checkpoint and the tail it kept are the request.
                    // Putting back the rows from before the checkpoint would keep
                    // the request from shrinking, and the host would compact again
                    // on every step.

                    // Only a matching legacy owner can preserve a frozen carrier.
                    // Unknown native wrappers must not become legacy state; the
                    // existing owner's rebuild policy owns retiring old text.
                    const legacy = await folds.read(draft.sessionID);
                    if (
                        legacy?.cutSeq === cut.seq &&
                        legacy.submittedSha === foldDigest(cut.data.summary ?? "")
                    ) {
                        const identity = await folds.observe({
                            sessionID: draft.sessionID,
                            cutSeq: cut.seq,
                            summary: cut.data.summary ?? "",
                            rendered: incoming,
                            onHard: (reason) => {
                                sessionLog(draft.sessionID, `HARD reason=${reason}`);
                                materialize(draft);
                                requestPendingMaterialization(
                                    pendingMaterializationSessions,
                                    draft.sessionID,
                                    "host_compaction",
                                );
                            },
                        });
                        const stored = identity.rendered
                            ? (identity.renderedSummary ?? identity.submitted)
                            : (cut.data.summary ?? "");
                        // A record rebuilt from a note checkpoint without a head of
                        // its own is not served: observe already requested the fold,
                        // and the restored rows below take the checkpoint's place.
                        if (servableCarrier(stored, identity.head)) {
                            checkpoint = structuredClone(identity.rendered ?? incoming);
                            submitted = stored;
                            // This owner record answered this very cut, so its head
                            // is the account the stored note stands for.
                            recordedHead = identity.head;
                            if (
                                draftSourceIdentity !== undefined &&
                                identity.cutSeq === cut.seq &&
                                identity.submittedSha === legacy.submittedSha &&
                                ownsCheckpoint(identity, cut.id)
                            )
                                legacyCarrier = {
                                    source: draftSourceIdentity,
                                    id: cut.id,
                                    seq: cut.seq,
                                    summaryDigest: identity.submittedSha,
                                };
                        } else
                            sessionLog(
                                draft.sessionID,
                                "v2 host fold: note checkpoint without a recorded head; serving restored history",
                            );
                    }
                    draft.messages.splice(
                        0,
                        draft.messages.length,
                        ...(await restoreAfterCheckpoint({
                            db,
                            reader,
                            draft,
                            messages: draft.messages,
                            cut: localCut,
                            incoming,
                            canRebuild: true,
                            onStartAtFirstRow: (id) => {
                                restoredFirstRow = id;
                            },
                        })),
                    );
                    if (!rustModeModuleClient)
                        legacyInstructions = await nativeFoldReplay?.leftOutForPass(
                            draft.sessionID,
                            cut,
                            reader,
                            "fallback",
                        );
                }
                // The host sends no row from before its checkpoint, and restoring left
                // out the ones the checkpoint record retired.
                const recorded = await nativeFoldReplay?.instructionRetirement(
                    draft.sessionID,
                    reader,
                );
                instructionRows = new Map(
                    bindKeptInstructionCoordinates(
                        draft.messages,
                        incoming || undefined,
                        reader,
                        draft.sessionID,
                        (row) => !!cut && row.seq < cut.seq && recorded?.(row) === true,
                    ).map((row) => [row.id, row]),
                );
                draft.messages = await retireInstructionMessages(
                    draft.sessionID,
                    reader,
                    draft.messages,
                    legacyInstructions?.leftOut,
                    recorded,
                );
                messageTimes = readTimes(reader, draft.messages);
                if (
                    !rustModeModuleClient &&
                    !compactionOff &&
                    lastRequestLackedHistoryHead(db, draft.sessionID, draft.messages)
                ) {
                    sessionLog(
                        draft.sessionID,
                        "the last request went out without the history head: rendering it again",
                    );
                    recordReturningHead(db, draft.sessionID);
                    rideChangedHead(draft.sessionID, null);
                }
            } finally {
                reader.close();
            }
            // On a turn the host did not compact, the array still starts at the top
            // of the conversation, and the module would be handed the whole history
            // again — the cost the fold exists to remove. On a turn it did compact,
            // the boundary message is already gone from the array and this is a
            // no-op. Both happen in an ordinary session. With compaction off no
            // boundary is recorded, so one left over from before the switch must
            // not cut the host's array: the host's own messages go out unchanged.
            if (rustModeModuleClient && db && !compactionOff) {
                const dropped = trimToRecordedBoundary(db, draft.sessionID, draft.messages);
                if (dropped > 0)
                    sessionLog(
                        draft.sessionID,
                        `v2 boundary trim: dropped ${dropped} messages before the module boundary`,
                    );
            }
            let nativeMessages: V2Message[] | undefined;
            if (nativeFoldReplay) {
                try {
                    nativeMessages = copyNativeInput(draft.messages);
                } catch {
                    nativeFoldReplay.invalidate(draft.sessionID, true);
                }
            }
            // A host checkpoint can replace the whole transport draft while we
            // still restore and send the same history. Compare the restored
            // input, so that a checkpoint carrier alone does not lose evidence.
            // The snapshot is taken before adaptPayload, whose result replaces
            // these messages with our tagged rendering.
            if (refusalPass)
                refusalPass.observeHistory(
                    snapshotRefusalHistory(draft.messages, readOpenCode2RefusalMessage),
                );
            const cutOffNotes = takeCutOffNotes(draft.messages);
            const mapped = adaptPayload(
                draft,
                syntheticIDs,
                messageTimes,
                anchorTimesOnly,
                instructionRows,
                cutOffNotes,
                !compactionOff,
            );
            const checkpointCovered = () => {
                if (upgradeCheckpointSequence === undefined) return true;
                const boundary = db
                    ?.prepare(
                        "SELECT cached_m0_last_baseline_end_message_id AS id FROM session_meta WHERE session_id=?",
                    )
                    .get(draft.sessionID) as { id: string | null } | undefined;
                const source = openStoreReader();
                try {
                    const last = source
                        .rowStampsThrough(draft.sessionID, upgradeCheckpointSequence - 1)
                        .filter((row) =>
                            (RAW_MESSAGE_TYPES as readonly string[]).includes(row.type),
                        )
                        .at(-1)?.seq;
                    const end = boundary?.id
                        ? source.sequenceForId(draft.sessionID, boundary.id)
                        : undefined;
                    return last === undefined || (end !== undefined && end >= last);
                } finally {
                    source.close();
                }
            };
            const draftForHostSizing = (
                messages: V2Message[],
                checkpointRebuildPermitted: boolean,
            ) => {
                let head: V2LkgCheckpointHead | undefined;
                if (checkpoint && submitted !== undefined) {
                    const rendered = structuredClone(checkpoint);
                    if (rendered.id && checkpointRebuildPermitted && checkpointCovered())
                        stripCheckpointRecentContext(rendered, submitted);
                    head = { checkpoint: rendered, submitted, head: recordedHead };
                }
                return renderCheckpointForSizing(draft, messages, head);
            };
            const transformInput = applyImageBudget
                ? {
                      ...mapped,
                      projectEmergencyWire: (
                          messagesForSizing: () => readonly MessageLike[],
                          checkpointRebuildPermitted: boolean,
                          imageBudgetRecovery: boolean,
                      ) => {
                          const sources = new Map<V2Message["content"][number], unknown>();
                          try {
                              const sizingDraft = draftForHostSizing(
                                  mapped.render(false, messagesForSizing(), sources),
                                  checkpointRebuildPermitted,
                              );
                              const sizing = budgetedDraft(sizingDraft, keptImageBudget);
                              if (!imageBudgetRecovery && !sizing.evictedImages) return undefined;
                              const estimate = estimateCheckpointRequest(
                                  sizingDraft,
                                  sizing.messages,
                              );
                              return {
                                  inputTokens:
                                      estimate.pressureTokens ??
                                      estimate.rawTokens ??
                                      estimate.tokens,
                                  toolTokenDeltas: imageBudgetToolTokenDeltas(
                                      sizingDraft,
                                      sizing.messages,
                                      sources,
                                  ),
                              };
                          } catch (error) {
                              sessionLog(
                                  draft.sessionID,
                                  "v2 image budget: could not size emergency reclaim:",
                                  error,
                              );
                              return undefined;
                          }
                      },
                      inputForFinalFit: (checkpointRebuildPermitted: boolean) => {
                          const sizingDraft = draftForHostSizing(
                              mapped.render(false),
                              checkpointRebuildPermitted,
                          );
                          const sizing = budgetedDraft(sizingDraft, keptImageBudget);
                          // Keep the shared estimator unless we can model a fixed image-budget
                          // eviction or have a checkpoint carrier to include in the count.
                          if ((!checkpoint || submitted === undefined) && !sizing.evictedImages)
                              return undefined;
                          return requestSizingInput(sizingDraft, sizing.messages);
                      },
                  }
                : mapped;
            bindSystemDateRequestIdentity(transformInput, draft);
            checkpointPassPermissions.delete(draft.sessionID);
            checkpointInputEstimates.delete(draft.sessionID);
            if (checkpoint && submitted !== undefined) {
                const projected = structuredClone(checkpoint);
                if (stripCheckpointRecentContext(projected, submitted)) {
                    // The checkpoint replaces the frozen history-head message
                    // after the shared transform. Measure it with the restored
                    // tail now so the scheduler can reduce an over-window
                    // request before it is sent. A checkpoint that stores the note
                    // is measured with the head it stands for, as before the note.
                    const estimate = estimateCheckpointRequest({
                        ...draft,
                        messages: [
                            withRecordedHead(checkpoint, submitted, recordedHead),
                            ...draft.messages,
                        ],
                    });
                    checkpointInputEstimates.set(draft.sessionID, {
                        tokens: estimate.tokens,
                        pressureTokens: estimate.pressureTokens ?? estimate.tokens,
                        hostAddedTokens: estimateCheckpointFraming(draft, projected, submitted),
                    });
                }
            }
            await createMessagesTransformHandler({
                ...wrapperStorageGuard,
                magicContext: { "experimental.chat.messages.transform": transform },
                compactionOff,
                // This hook changes the request after the wrapper (the
                // checkpoint head) and records what it returns itself.
                recordServed: false,
                replayFits: replayFits(mapped),
                replayFitIncludesHostChanges: applyImageBudget,
                onLkgReplay: restoreLkgSystem,
                rustReplayParticipant: () => transform?.getRustReplayParticipant() ?? null,
            })(
                {},
                transformInput as unknown as Parameters<
                    ReturnType<typeof createMessagesTransformHandler>
                >[1],
            );
            mapped.commit();
            // Advance the saved value only if the shared reclaim gate let the
            // request omit the restored rows and the hook returns it rather
            // than replaying a saved request or refusing the turn.
            if (pass.legacyCoveredReclaimPermitted && replayHead === undefined)
                pass.stageLegacyRetirement = legacyInstructions?.stageRetirement;
            if (
                replayHead === undefined &&
                (pass.recoveredCheckpointID ||
                    (previousRecovery &&
                        pass.nativeReplayCheckpointID === previousRecovery.checkpointID))
            ) {
                // A first-row recovery restores instructions as raw rows. If
                // the transform rendered summaries, use its new boundary to
                // identify which of those instructions the next pass can drop.
                let coveredAfterRestore: Set<string> | undefined;
                if (pass.recoveredCheckpointID && restoredFirstRow) {
                    try {
                        const end = db
                            .prepare(
                                "SELECT cached_m0_last_baseline_end_message_id AS id FROM session_meta WHERE session_id=?",
                            )
                            .get(draft.sessionID) as { id: string | null } | undefined;
                        if (end?.id) {
                            const source = openStoreReader();
                            try {
                                const seq = source.sequenceForId(draft.sessionID, end.id);
                                if (seq !== undefined)
                                    coveredAfterRestore = new Set(
                                        source
                                            .instructionRowsThrough(draft.sessionID, seq)
                                            .map(({ id }) => id),
                                    );
                            } finally {
                                source.close();
                            }
                        }
                    } catch {
                        // This diagnostic must not stop a prepared request.
                    }
                }
                pass.servedInstructionIDs = new Set(
                    mapped.messages.flatMap(({ info, parts }) => {
                        const id = hostInstructionRowID(info);
                        if (
                            !id ||
                            info.role !== "system" ||
                            (pass.recoveredCheckpointID &&
                                !isCoveredInstructionRow(info) &&
                                !coveredAfterRestore?.has(id)) ||
                            !parts.some((value) => {
                                const part = value as { type?: string; text?: unknown } | null;
                                return (
                                    part?.type === "text" &&
                                    typeof part.text === "string" &&
                                    part.text.length > 0
                                );
                            })
                        )
                            return [];
                        return [id];
                    }),
                );
            }
            const checkpointPermission = checkpointPassPermissions.get(draft.sessionID);
            checkpointPassPermissions.delete(draft.sessionID);
            checkpointInputEstimates.delete(draft.sessionID);
            if (checkpoint?.id && checkpointPermission && replayHead === undefined) {
                if (checkpointCovered()) {
                    const checkpointID = checkpoint.id;
                    const stripped = await folds.stripRecentContext(draft.sessionID, checkpointID);
                    if (stripped?.rendered) {
                        checkpoint = structuredClone(stripped.rendered);
                        if (
                            upgradeCheckpointSequence !== undefined &&
                            draftSourceIdentity !== undefined
                        )
                            await nativeFoldReplay?.checkpointCovered(
                                draft.sessionID,
                                checkpointID,
                                draftSourceIdentity,
                            );
                    }
                }
            }
            // Keep the transform decision this pass staged (if any) together with
            // the store sequence captured before the request; the next pass binds it
            // to the reply written after that sequence.
            stageOpenCodeV2TransformDecision({
                sessionId: draft.sessionID,
                responseAfterSequence,
            });
            if (db) {
                await deliverPendingChannel2(
                    context,
                    db,
                    draft.sessionID,
                    channel1.get(draft.sessionID),
                );
            }
            // A replayed request gets the checkpoint head it was served with;
            // any other pass gets the one it worked out from its own checkpoint.
            const head =
                replayHead !== undefined
                    ? replayHead
                    : checkpoint && submitted !== undefined
                      ? {
                            checkpoint,
                            submitted,
                            ...(recordedHead === undefined ? {} : { head: recordedHead }),
                        }
                      : null;
            const servedHead = head && structuredClone(head);
            const headApplied = head ? applyCheckpointHead(draft, head) : false;
            if (headApplied && replayHead === undefined) pass.legacyCarrier = legacyCarrier;
            if (
                nativeMessages &&
                draftSourceIdentity !== undefined &&
                (!checkpoint || upgradeCheckpointSequence !== undefined)
            ) {
                try {
                    const state = db && getOrCreateSessionMeta(db, draft.sessionID);
                    const boundary = db
                        ?.prepare(
                            "SELECT cached_m0_last_baseline_end_message_id AS id FROM session_meta WHERE session_id=?",
                        )
                        .get(draft.sessionID) as { id: string | null } | undefined;
                    await nativeFoldReplay?.capture(
                        draft,
                        nativeMessages,
                        draftSourceIdentity,
                        boundary?.id && state?.cachedM0Bytes
                            ? { id: boundary.id, summary: state.cachedM0Bytes.toString("utf8") }
                            : undefined,
                        restoredFirstRow,
                    );
                } catch (error) {
                    nativeFoldReplay?.invalidate(draft.sessionID, true);
                    sessionLog(
                        draft.sessionID,
                        "v2 host fold: optional capture unavailable",
                        error,
                    );
                }
            } else if (
                checkpoint &&
                draftSourceIdentity !== undefined &&
                replayHead === undefined
            ) {
                try {
                    await nativeFoldReplay?.proveBlockedControls(draft, draftSourceIdentity);
                } catch (error) {
                    sessionLog(
                        draft.sessionID,
                        "v2 host fold: effort controls stay unproven",
                        error,
                    );
                }
            }
            if (checkpointPermission === true && replayHead === undefined)
                admissionRebuildPasses.add(draft.sessionID);
            const captureLkgSystem = () => {
                const capturedSlot = getSlot(draft.sessionID);
                if (
                    capturedSlot &&
                    (!slotAtEntry ||
                        capturedSlot.capturedAt !== slotAtEntry.capturedAt ||
                        capturedSlot.captureSequence !== slotAtEntry.captureSequence ||
                        capturedSlot.jsonPrefix !== slotAtEntry.jsonPrefix)
                ) {
                    lkgSystems.capture(
                        draft.sessionID,
                        capturedSlot,
                        { system: systemAtEntry, checkpoint: checkpointAtEntry ?? null },
                        draft.system,
                        headApplied ? servedHead : null,
                    );
                }
            };
            const commitHostShapeRepair = pass.commitHostShapeRepair;
            if (commitHostShapeRepair) {
                pass.commitHostShapeRepair = (visibleIDs) => {
                    commitHostShapeRepair(visibleIDs);
                    try {
                        captureLkgSystem();
                    } catch {
                        // The shape decision is durable. A failed replay snapshot cannot refuse it.
                        lkgSystems.forget(draft.sessionID);
                    }
                };
            } else captureLkgSystem();
            return "managed";
        } catch (error) {
            if (error instanceof V2LkgAdmissionReplay) return "managed";
            if (error instanceof V2ContextRefusal) throw error;
            if (!compactionOff && isFailClosedBlockingError(error)) {
                await refuseUnavailableStorage(draft.sessionID, error.reason);
                return "skipped";
            }
            if (
                !compactionOff &&
                (isTransientSqliteError(error) || error instanceof StorageBusyRefusalError)
            ) {
                if (isTransientSqliteError(error)) {
                    // Rebuild the input from the host's own messages: the failed pass
                    // may have stopped anywhere, after restoring rows or not.
                    const input = await buildReplayInput();
                    try {
                        if (!input) throw new StorageBusyRefusalError(error, "v2-context");
                        const { mapped } = input;
                        await createMessagesTransformHandler({
                            ...wrapperStorageGuard,
                            recordServed: false,
                            replayFits: replayFits(mapped),
                            replayFitIncludesHostChanges: applyImageBudget,
                            onLkgReplay: restoreLkgSystem,
                            rustReplayParticipant: () =>
                                transform?.getRustReplayParticipant() ?? null,
                            magicContext: {
                                "experimental.chat.messages.transform": async () => {
                                    throw error;
                                },
                            },
                        })(
                            {},
                            mapped as unknown as Parameters<
                                ReturnType<typeof createMessagesTransformHandler>
                            >[1],
                        );
                        mapped.commit();
                        adoptReplay(input.draft);
                        return "managed";
                    } catch (replayError) {
                        if (isFailClosedBlockingError(replayError)) {
                            await refuseUnavailableStorage(draft.sessionID, replayError.reason);
                            return "skipped";
                        }
                        if (!(replayError instanceof StorageBusyRefusalError)) throw replayError;
                    }
                }
                const refusal =
                    error instanceof StorageBusyRefusalError
                        ? error
                        : new StorageBusyRefusalError(error, "v2-context");
                pushNotification(
                    "toast",
                    { message: STORAGE_BUSY_MESSAGE, variant: "error" },
                    draft.sessionID,
                );
                storeStorageNotice(
                    draft.sessionID,
                    `${STORAGE_NOTICE_PREFIX}${STORAGE_BUSY_MESSAGE}`,
                    "busy",
                );
                await refuseBeforeProvider(
                    context.session,
                    draft.sessionID,
                    "storage-busy",
                    refusal,
                );
                throw new V2ContextRefusal(STORAGE_BUSY_MESSAGE, { cause: refusal });
            }
            // Failures before the shared wrapper (for example adapting host
            // history) also cannot hand the provider an unmanaged draft.
            const managedError =
                !compactionOff && !isBlockingV2TransformError(error)
                    ? new DegradedPassRefusalError("v2-context-failed", { cause: error })
                    : error;
            if (isBlockingV2TransformError(managedError)) {
                // These errors mean the shared transform cannot prove a safe prompt.
                // Native compaction owns recovery when Magic Context compaction is off.
                if (!compactionOff) {
                    // The host records an interrupted turn without its reason, so
                    // say on the TUI's notification channel what the user can do.
                    if (
                        managedError instanceof UnresolvedHistoryBoundaryError ||
                        managedError instanceof UnmanagedOverWindowError ||
                        managedError instanceof DegradedPassRefusalError
                    ) {
                        pushNotification(
                            "toast",
                            { message: managedError.message, variant: "error" },
                            draft.sessionID,
                        );
                    }
                    await refuseBeforeProvider(
                        context.session,
                        draft.sessionID,
                        "blocking-transform-error",
                        managedError,
                    );
                    throw new V2ContextRefusal("Magic Context refused to send an unsafe prompt.", {
                        cause: managedError,
                    });
                }
                log("[magic-context] compaction-off: fail-closed inert, passing through", error);
            } else {
                // Only compaction-off reaches here: with compaction on every
                // other error became a refusal above. Magic Context restores
                // nothing in this mode, even after a host checkpoint, so the
                // host's own request is the one to send. Another
                // plugin can also poison the shared draft; do not fail an
                // otherwise viable turn.
                log("[magic-context] v2 context unavailable", error);
            }
            return "skipped";
        }
    };
    /**
     * Hand the request this hook returns to the served check (served-check.ts),
     * or count the refusal when the hook threw. Runs after every statement
     * that can still refuse the turn; a refusal that interrupts the turn and
     * returns was noted by refuseBeforeProvider. Hidden maintenance children
     * and Rust mode are outside the check. Never throws.
     */
    const finishServedRequest = (draft: SessionContext, returned: boolean): void => {
        try {
            const sessionID = draft.sessionID;
            if (!returned) countServedRefusal(sessionID);
            else if (
                rustModeModuleClient ||
                deletedSessions.has(sessionID) ||
                hiddenChildHook.owns(sessionID)
            )
                forgetServedRecord(sessionID);
            else
                commitServedRequest({
                    sessionId: sessionID,
                    host: "opencode2",
                    messages: draft.messages,
                    providerID: draft.model.providerID,
                    modelID: draft.model.id,
                    compactionOff,
                });
        } catch (error) {
            sessionLog(draft.sessionID, "served check skipped:", error);
        }
    };
    const refuseOversizedRequest = async (
        draft: SessionContext,
        {
            managedContext = false,
            generate = false,
            generateReplay = false,
            fitGenerationAtStart = fitCatalogGeneration,
        } = {},
    ) => {
        const hasCheckpoint = draft.messages.some((message) =>
            message.content.some(
                (part) =>
                    part.type === "text" &&
                    typeof part.text === "string" &&
                    part.text.startsWith("<conversation-checkpoint>"),
            ),
        );
        const checkBudget = applyImageBudget && (managedContext || generate);
        if (!hasCheckpoint && !checkBudget) return;
        const checkGenerate = applyImageBudget && generate;
        const key = fitModelKey(draft);
        const imagesInvalidated = () =>
            checkBudget &&
            managedContext &&
            fitGenerationAtStart !== fitCatalogGeneration &&
            hasDeclaredImages(draft.messages);
        const refreshInvalidatedImages = async () => {
            // A second update may arrive while model.list is pending. Retry once;
            // if it happens again, size the untrimmed draft instead of waiting for another refresh.
            for (let attempt = 0; attempt < 2; attempt++) {
                const generation = fitCatalogGeneration;
                await withoutSqliteTransformPass(() => prepareFitCatalog(draft, true));
                if (fitCatalogGeneration === generation) break;
            }
        };
        if (imagesInvalidated()) await refreshInvalidatedImages();
        else if (
            checkBudget &&
            generate &&
            !imageBudgetModels.get(key) &&
            hasDeclaredImages(draft.messages)
        )
            await prepareFitCatalog(draft);
        let sizing = applyImageBudget ? budgetedDraft(draft) : undefined;
        const useUntrimmedSizing = () =>
            imagesInvalidated() && !imageBudgetModels.get(key)?.runtimeProvider;
        let sizeUntrimmed = useUntrimmedSizing();
        // A side question can overflow even on a replay miss with no images.
        const shouldSize = () =>
            hasCheckpoint || checkGenerate || sizing?.evictedImages || sizeUntrimmed;
        if (!shouldSize()) return;
        const resolveLimit = () => {
            const { providerID, id } = draft.model;
            const context = {
                db: storage.current() ?? undefined,
                sessionID: draft.sessionID,
                readOnly: generate,
            };
            return (
                resolveContextWindowGeometry(providerID, id, context)?.usableHard ??
                resolveTrustedContextLimit(providerID, id, context)
            );
        };
        // The pre-budget hosts retain the checkpoint guard's original limit
        // source, including its decision to serve a draft with no input limit.
        let limit = applyImageBudget
            ? resolveLimit()
            : (draft.model.limit?.input ?? draft.model.limit?.context);
        if (!applyImageBudget && !limit) return;
        if (applyImageBudget && limit === undefined) {
            const generation = fitCatalogGeneration;
            await prepareFitCatalog(draft);
            if (imagesInvalidated() && generation !== fitCatalogGeneration) {
                await refreshInvalidatedImages();
                sizing = budgetedDraft(draft);
                sizeUntrimmed = useUntrimmedSizing();
                if (!shouldSize()) return;
            }
            limit = resolveLimit();
        }
        if (limit === undefined) {
            if (!loggedUnknownFitLimits.get(key)) {
                loggedUnknownFitLimits.set(key, true);
                sessionLog(
                    draft.sessionID,
                    `v2 final fit: input window unavailable for ${key}; sending without a final size decision`,
                );
            }
            return;
        }
        const kind = hasCheckpoint
            ? "checkpoint"
            : generateReplay
              ? "generate-replay"
              : "image-budget";
        let estimate: ReturnType<typeof estimateCheckpointRequest>;
        try {
            estimate = estimateCheckpointRequest(draft, sizing?.messages, sizeUntrimmed);
        } catch (cause) {
            if (generate)
                sessionLog(draft.sessionID, `v2 generate refusal: arm=${kind}-fit-estimate`);
            else
                await refuseBeforeProvider(
                    context.session,
                    draft.sessionID,
                    `${kind}-fit-estimate`,
                    cause,
                );
            throw new V2ContextRefusal(
                hasCheckpoint
                    ? "Magic Context could not size the host checkpoint."
                    : "Magic Context could not size the outgoing request.",
                {
                    cause,
                },
            );
        }
        const measured =
            estimate.refusalGrade && Number.isFinite(estimate.refusalTokens)
                ? estimate.refusalTokens
                : undefined;
        // Without measured counts for this provider and model, the widened
        // estimate alone does not show overflow. Still stop a request whose
        // unscaled count is clearly over the window.
        const tokens = measured ?? estimate.rawTokens ?? 0;
        const oversized =
            measured !== undefined ? tokens > limit : isClearlyOverWindow(tokens, limit);
        if (!oversized) return;
        const message = hasCheckpoint
            ? "Magic Context refused an oversized host checkpoint."
            : "Magic Context refused a request over the model's context window.";
        const detail = `estimated input ${tokens} tokens exceeds the usable input limit of ${limit} tokens`;
        // Generate shares the primary session ID, not its pending turn or recovery state.
        if (generate) {
            sessionLog(draft.sessionID, `v2 generate refusal: arm=${kind}-over-window ${detail}`);
            throw new V2ContextRefusal(message);
        }
        if (!applyImageBudget) {
            await refuseBeforeProvider(context.session, draft.sessionID, "checkpoint-over-window");
            throw new V2ContextRefusal(message);
        }
        if (kind === "image-budget" && db && !rustModeModuleClient) {
            // The local refusal has no provider limit to learn. Arm the existing
            // recovery path with the rejected input, not a new provider sample.
            try {
                recordOverflowDetected(
                    db,
                    draft.sessionID,
                    undefined,
                    fitModelKey(draft),
                    "image_budget_over_window",
                    undefined,
                    tokens,
                );
            } catch (error) {
                sessionLog(
                    draft.sessionID,
                    "v2 image budget: overflow recovery write failed:",
                    error,
                );
            }
        }
        pushNotification(
            "toast",
            {
                message: `Magic Context did not send the request: about ${tokens.toLocaleString()} input tokens exceed the usable input limit of ${limit.toLocaleString()} tokens. Try removing attachments or shortening the prompt.`,
                variant: "error",
            },
            draft.sessionID,
        );
        await refuseBeforeProvider(context.session, draft.sessionID, `${kind}-over-window`, detail);
        throw new V2ContextRefusal(message);
    };
    const withContextHold = (
        draft: SessionContext,
        run: (pass: V2ContextPass, hidden: boolean) => Promise<void>,
    ) =>
        withV2ContextPass(draft.sessionID, (pass) => {
            // Learn the host's message and attachment classes, so attachments on rows restored
            // after a host checkpoint can be rebuilt in the host's own shape.
            rememberHostMedia(draft.messages);
            if (hiddenChildHook.apply(draft)) return run(pass, true);
            return withPassHold(draft.sessionID, () => run(pass, false));
        });
    await context.session.hook("context", (draft) =>
        withContextHold(draft, async (pass, routedHidden) => {
            hostFoldIdle?.active(draft.sessionID);
            servedLegacyCarriers.delete(draft.sessionID);
            const previousRecovery = recoveredInstructions.peek(draft.sessionID);
            recoveredInstructions.delete(draft.sessionID);
            // A hidden maintenance run (summary or dreamer) never asks a `/btw`
            // side question, so it prepares no replay, and it must not replace
            // the replay saved for the person's own session.
            const hiddenChild = hiddenChildHook.owns(draft.sessionID);
            if (!compactionOff && !hiddenChild && !rustModeModuleClient)
                httpRefusalCounts.release(draft.sessionID);
            const refusalPass =
                compactionOff || hiddenChild || rustModeModuleClient
                    ? undefined
                    : refusalCounts.begin(
                          draft.sessionID,
                          undefined,
                          latestDraftAssistantID(draft.messages),
                      );
            const anchor =
                compactionOff || hiddenChild ? undefined : generateReplayAnchor(draft.messages);
            beginServedRequest(draft.sessionID);
            const fitGenerationAtStart = fitCatalogGeneration;
            const deletedAtStart = deletedSessions.has(draft.sessionID);
            let returned = false;
            let outcome: Awaited<ReturnType<typeof runManagedContext>>;
            try {
                outcome = routedHidden
                    ? "skipped"
                    : refusalPass
                      ? await withProviderRefusalPass(draft.sessionID, refusalPass, () =>
                            runManagedContext(draft, pass, previousRecovery, refusalPass),
                        )
                      : await runManagedContext(draft, pass, previousRecovery);
                // Restoring a host checkpoint can replace a user-shaped tail with the last reply.
                if (
                    !pass.refused &&
                    pass.storageNoticeWake &&
                    draft.messages.at(-1)?.role === "assistant"
                ) {
                    await refuseBeforeProvider(
                        context.session,
                        draft.sessionID,
                        "storage-notice-turn",
                        "request ends with the previous reply",
                    );
                }
                // A handler can interrupt and still return normally. Do not
                // admit or save that draft after the refusal.
                if (pass.refused) {
                    returned = true;
                    return;
                }
                if (!compactionOff)
                    await refuseOversizedRequest(draft, {
                        managedContext: outcome === "managed" && !hiddenChild,
                        fitGenerationAtStart,
                    });
                if (
                    !deletedSessions.has(draft.sessionID) &&
                    admissionRebuildPasses.has(draft.sessionID)
                ) {
                    await nativeFoldReplay?.commitLegacyUpgrade(draft.sessionID, true);
                    await nativeFoldReplay?.commitEditedAdmission(draft.sessionID);
                    if (db && hostFoldIdle && !isDisposed()) {
                        const meta = getOrCreateSessionMeta(db, draft.sessionID);
                        // Timers do not survive reloads. Recover an expired window
                        // only after the shared transform has actually rebuilt the
                        // request for some other reason (an expired cache alone
                        // never rebuilds). A pass that only replays the served
                        // request must never queue a host compaction.
                        if (
                            computeHardCacheExpired(
                                meta.cacheTtl,
                                meta.lastResponseTime,
                                Date.now(),
                            )
                        )
                            hostFoldIdle.idle(
                                draft.sessionID,
                                meta.cacheTtl,
                                meta.lastResponseTime,
                            );
                    }
                }
                // This request is sent as built. Recording what it left out
                // because of an old checkpoint record never refuses it: until
                // the value is recorded, the next pass works it out from the
                // same record and leaves out the same rows.
                if (!deletedSessions.has(draft.sessionID)) {
                    let recorded = false;
                    try {
                        pass.stageLegacyRetirement?.();
                        recorded = nativeFoldReplay?.commitPassLeftOut(draft.sessionID) ?? true;
                    } catch {
                        recorded = false;
                    }
                    if (!recorded)
                        sessionLog(
                            draft.sessionID,
                            "v2 host fold: instruction rows an older checkpoint record left out were not recorded; the next pass leaves them out again",
                        );
                }
                if (!deletedSessions.has(draft.sessionID)) forgetCoveredCutOffs(draft.sessionID);
                // Set last: the admission commits above can still throw, and a
                // throw here refuses the turn, so no request reaches the provider.
                if (!deletedSessions.has(draft.sessionID) && !pass.refused) {
                    pass.commitHostShapeRepair?.(
                        new Set(
                            draft.messages.flatMap((message) =>
                                message.role === "system" && message.id ? [message.id] : [],
                            ),
                        ),
                    );
                    if (pass.legacyCarrier)
                        servedLegacyCarriers.set(draft.sessionID, pass.legacyCarrier);
                }
                returned = true;
            } finally {
                endSystemDateRequest(historyRefreshSessions, draft.sessionID, draft);
                admissionRebuildPasses.delete(draft.sessionID);
                nativeFoldReplay?.cancelLegacyUpgrade(draft.sessionID);
                nativeFoldReplay?.cancelEditedAdmission(draft.sessionID);
                nativeFoldReplay?.cancelPassLeftOut(draft.sessionID);
                checkpointInputEstimates.delete(draft.sessionID);
                checkpointPassPermissions.delete(draft.sessionID);
                foldedInstructionIDs.delete(draft.sessionID);
                // A deletion that arrived while this request ran has already freed the
                // saved messages and their system prompt. The transform may have saved
                // them again since, and no later event frees them.
                if (deletedSessions.has(draft.sessionID)) {
                    dropSlot(draft.sessionID, "session_deleted");
                    clearTailHygieneSnapshot(draft.sessionID);
                    sharedLkgEntryDigests.forget(draft.sessionID);
                    // The rows this request wrote after the deletion would stay for
                    // good. A chat already deleted when its request began has come
                    // back, and the event that says so was missed: keep its rows.
                    if (!deletedAtStart) {
                        try {
                            clearDeletedRows(draft.sessionID);
                        } catch (error) {
                            sessionLog(
                                draft.sessionID,
                                "v2 clean-up after a deletion during a request failed:",
                                error,
                            );
                        }
                    }
                }
                finishServedRequest(draft, returned);
                finishTokenCountSidecar(
                    returned && !pass.refused && !deletedSessions.has(draft.sessionID),
                );
            }
            if (pass.servedInstructionIDs && !deletedSessions.has(draft.sessionID)) {
                const served = pass.servedInstructionIDs;
                if (
                    previousRecovery &&
                    previousRecovery.checkpointID === pass.nativeReplayCheckpointID
                ) {
                    const left = [...previousRecovery.coveredInstructionIDs].filter(
                        (id) => !served.has(id),
                    ).length;
                    if (left > 0) {
                        try {
                            sessionLog(
                                draft.sessionID,
                                `v2 host fold: after history recovery, the native record for checkpoint ${previousRecovery.checkpointID} was re-admitted; ${left} covered instruction ${left === 1 ? "row is" : "rows are"} no longer sent, changing the cached prefix once`,
                            );
                        } catch {
                            // A diagnostic cannot interrupt a prepared request.
                        }
                    }
                }
                if (pass.recoveredCheckpointID && served.size > 0)
                    recoveredInstructions.set(draft.sessionID, {
                        checkpointID: pass.recoveredCheckpointID,
                        coveredInstructionIDs: served,
                    });
            }
            // The shared last-good-request slot is saved before m[0] is replaced
            // by a host checkpoint message. Save the final message array here
            // so side questions reuse the exact history handed back to the host.
            if (compactionOff)
                sessionLog(draft.sessionID, "generate replay capture skipped: compaction-disabled");
            else if (
                !pass.refused &&
                outcome === "managed" &&
                !hiddenChild &&
                !deletedSessions.has(draft.sessionID)
            )
                generateReplay.capture(draft, anchor);
            if (
                refusalPass &&
                !pass.refused &&
                outcome === "managed" &&
                draft.system.some((part) => part.text)
            ) {
                const saved = { ...draft };
                refusalPass.freeze(`${saved.model.providerID}/${saved.model.id}`, () =>
                    estimateFrozenRequestInputTokens(
                        requestSizingInput(
                            saved,
                            applyImageBudget ? budgetedDraft(saved).messages : undefined,
                        ),
                    ),
                );
            }
            finishRestoredMedia(draft, context.app?.version);
        }),
    );
    await context.session.hook("generate", async (draft) => {
        const managed = !compactionOff && !deletedSessions.has(draft.sessionID);
        // The replay anchor describes the host's original history. Strip after
        // matching it so notices appended to the tail cannot reach the provider.
        const replayed = managed && (await generateReplay.apply(draft));
        try {
            await dropRequestStorageNotices(draft);
        } catch (error) {
            sessionLog(
                draft.sessionID,
                "v2 side question: storage notice lookup failed; sending without notice filtering",
                error,
            );
        }
        if (managed)
            await refuseOversizedRequest(draft, { generate: true, generateReplay: replayed });
        // The metadata-triggered conversion is known for the context hook only.
        if (replayed) finishRestoredMedia(draft, undefined);
    });
    // Warm eagerly for cold sidebar/status reads; a failed startup warm releases
    // its latch and the context hook above retries after the host catalog settles.
    void withoutSqliteTransformPass(() => warmModelLimitCacheFromCatalog(context));
    // OpenCode 2 never runs the v1 server() lane. Start the RPC surface here so
    // the terminal TUI can read the v2 lane's draft-authoritative session state.
    const rpcLiveSessionState = createV2RpcLiveSessionState({
        liveModelBySession: liveModels,
        variantBySession: variants,
        agentBySession: agents,
        channel1StateBySession: channel1,
        historyRefreshSessions,
        pendingMaterializationSessions,
        systemPromptRefreshSessions,
        sessionDirectoryBySession: sessionDirectories,
    });
    const storageDir = getMagicContextStorageDir();
    const rpcServer = new MagicContextRpcServer(storageDir, directory);
    let rpcStopped = false;
    cleanup.rpc = () => {
        rpcStopped = true;
        rpcServer.stop();
    };
    registerRpcHandlers(rpcServer, {
        directory,
        config,
        client: undefined,
        historianDisposalSignal: shutdownSignal,
        liveSessionState: rpcLiveSessionState,
        getDatabase: () => {
            try {
                return storage.require();
            } catch {
                return null;
            }
        },
        rustModeModuleClient,
        hiddenCompletionExecutor: storageOpenedAtBoot
            ? hiddenCompletionExecutor
            : lateHiddenExecutor,
        compactionMarkerStrategy: v2CompactionMarkerStrategy,
        prepareHistorySession,
        readForkHistoryGap: (database, sessionID) =>
            readForkHistoryGap(database, openStoreReader, sessionID),
        readCheckpointInstructions: (sessionID) => {
            try {
                const reader = openStoreReader();
                try {
                    return reader.checkpointInstructionEstimate(sessionID);
                } finally {
                    reader.close();
                }
            } catch {
                // A missing host reading must not hide the rest of the status.
                return undefined;
            }
        },
        readSessionDirectory: async (sessionID) => {
            try {
                return (await context.session.get({ sessionID })).location?.directory ?? null;
            } catch {
                return null;
            }
        },
        readSelectedSessionModel: async (sessionID) => {
            try {
                const model = (await context.session.get({ sessionID })).model;
                if (model) return { providerID: model.providerID, modelID: model.id };
            } catch {
                // Older hosts or unavailable sessions can still use saved model geometry.
            }
        },
        storageDir,
        getDebugMemoryHolders: () => ({
            generateReplay: generateReplay.stats(),
            lkgSystemReplay: lkgSystems.stats(),
        }),
    });
    // The v2 TUI reaches manual dreaming through RPC because this host has no
    // command-template path. The run continues in the background and reports its
    // result through the notification socket.
    rpcServer.handle("dream", async (params) => {
        if (shutdownSignal.aborted) return { ok: false, error: "reloading" };
        const sessionId = String(params.sessionId ?? "");
        if (!sessionId) return { ok: false, error: "no session" };
        // Sample the live configuration per request, as the scheduled runs do:
        // `dreamer.disable` and the live dreamer settings (model, variant,
        // fallback_models, per-task overrides) apply without a restart. The
        // disabled check and the run read the same sample.
        const sampled = dreamerRunConfig(config, liveConfigReader.poll().effective);
        const manualDreamer =
            config.dreamer && sampled.dreamer?.disable !== true
                ? (sampled.dreamer ?? config.dreamer)
                : undefined;
        if (!manualDreamer || !hiddenCompletionExecutor) {
            pushNotification(
                "toast",
                { message: "Dreaming is not configured for this project.", variant: "warning" },
                sessionId,
            );
            return { ok: false, error: "dreamer unavailable" };
        }
        const requested = resolveManualDreamTask(params.task);
        if (requested.error) {
            pushNotification("toast", { message: requested.error, variant: "warning" }, sessionId);
            return { ok: false, error: requested.error };
        }
        try {
            db = storage.require();
        } catch {
            const reason = storage.reason();
            pushNotification(
                "toast",
                {
                    message: `Dreaming is unavailable: ${reason ? formatFailClosedBlockingSummary(reason) : "context storage is not durable."}`,
                    variant: "error",
                },
                sessionId,
            );
            return { ok: false, error: "storage unavailable" };
        }
        const runDb = db;
        const runExecutor = hiddenCompletionExecutor;
        void runManualDreamNow({
            db: runDb,
            dreamer: manualDreamer,
            smartNotesEnabled: config.smart_notes.enabled,
            memoryEnabled: config.memory.enabled,
            projectIdentity:
                resolveProjectIdentityForSession(directory, config.allow_home_project) ?? "",
            directory,
            language: config.language,
            mural: sampled.mural,
            executor: runExecutor,
            signal: shutdownSignal,
            sessionId,
            ...(requested.task !== undefined ? { task: requested.task } : {}),
        })
            .then(({ summary, unsupportedTasks }) => {
                if (shutdownSignal.aborted) return;
                // When an explicitly requested task is unsupported, omit the
                // otherwise misleading "No enabled dream tasks" empty summary.
                const hasSummaryContent =
                    summary.ran.length > 0 ||
                    summary.failed.length > 0 ||
                    summary.skippedNoWork.length > 0 ||
                    (summary.skipped?.length ?? 0) > 0 ||
                    summary.deferredBusy.length > 0 ||
                    Object.keys(summary.backlogBefore ?? {}).length > 0 ||
                    Object.keys(summary.backlogAfter ?? {}).length > 0;
                const message = [
                    hasSummaryContent || unsupportedTasks.length === 0
                        ? summarizeManualDream(summary)
                        : undefined,
                    unsupportedTasks.length > 0
                        ? [
                              renderUserFacingFailure("dream_task_needs_tool_loop", "plain"),
                              formatUnsupportedDreamTasks(
                                  unsupportedTasks,
                                  userFacingFailureCode("dream_task_needs_tool_loop"),
                              ),
                          ].join("\n")
                        : undefined,
                ]
                    .filter((line) => line !== undefined)
                    .join("\n\n");
                pushNotification(
                    "action",
                    {
                        action: "show-result-dialog",
                        title: "Magic Context dream run",
                        message,
                    },
                    sessionId,
                );
            })
            .catch((error) => {
                if (shutdownSignal.aborted) return;
                pushNotification(
                    "toast",
                    { message: `Dream run failed: ${getErrorMessage(error)}`, variant: "error" },
                    sessionId,
                );
            });
        return { ok: true };
    });
    // Server-side command registration: this is what makes /ctx-* reachable from
    // `opencode run`, the HTTP API and Desktop rather than only from the terminal
    // UI's own keymap.
    await registerV2Commands({
        command: context.command,
        rpc: rpcServer,
        directory,
        compactionEnabled: !compactionOff,
    });
    // Start the RPC server asynchronously after plugin construction returns so
    // Bun.serve and its discovery-file write do not consume the host's deadline.
    inRootAsyncContext(() =>
        setTimeout(() => {
            if (rpcStopped) return;
            void rpcServer
                .start()
                .catch((error) => log("[magic-context] v2 RPC server failed to start", error));
        }, 0),
    );
    if (!storageOpenedAtBoot) {
        stopStorageRecovery = startV2StorageRecovery(storage, shutdownSignal, (database) => {
            db = database;
            void recoverHiddenWork(database);
        });
    }
}

import {
    clearPendingMaterialization,
    requestPendingMaterialization,
} from "../../hooks/magic-context/pending-materialization";
import {
    bindSystemDateOutput,
    bindSystemDateRequestIdentity,
    endSystemDateRequest,
    registerSystemDateRefresh,
} from "../../hooks/magic-context/system-date-refresh";
import { inRootAsyncContext } from "../../shared/sqlite";
