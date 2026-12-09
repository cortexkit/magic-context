import { DEFAULT_HISTORIAN_TIMEOUT_MS } from "../../config/schema/magic-context";
import { prepareCompactionMarkerCandidates } from "../../features/magic-context/compaction-marker";
import { embedAndStoreCompartmentChunks } from "../../features/magic-context/compartment-embedding";
import { insertCompartmentEvents } from "../../features/magic-context/compartment-events";
import { isCompartmentLeaseHeld } from "../../features/magic-context/compartment-lease";
import {
    appendCompartments,
    getCompartments,
    getLastCompartmentEndMessage,
    getLastCompartmentEndMessageId,
} from "../../features/magic-context/compartment-storage";
import { externalHistorianFailureReason } from "../../features/magic-context/historian-failure-reason";
import {
    embedPromotedFacts,
    promoteSessionFactsDurable,
} from "../../features/magic-context/memory";
import { tsOwnsMemory } from "../../features/magic-context/memory/lifecycle-applier";
import {
    resolveProjectIdentity,
    shouldSkipHomeProjectMemory,
} from "../../features/magic-context/memory/project-identity";
import {
    resolveSessionProjectIdentity,
    UnprovenCachedProjectOwnerError,
} from "../../features/magic-context/memory/session-identity-decision";
import { ModuleMemoryAuthorityError } from "../../features/magic-context/memory/storage-memory";
import {
    allocateTurnOneSend,
    blocksSentToHistorian,
    commitTurnOnePublication,
    readTurnOneFailureCount,
    recordTurnOneCounter,
    selectTurnOneExecution,
    sweepDormantTurnTwo,
    type TurnOneFact,
    type TurnOneSend,
    turnOneCounterKey,
    turnOneProfileAuthorized,
} from "../../features/magic-context/memory/turn-one-publication";
import {
    freezeTurnOneProfile,
    persistTurnOneAuthorization,
} from "../../features/magic-context/memory/turn-two";
import {
    clearEmergencyDrainLatch,
    clearEmergencyRecovery,
    clearHistorianDrainFailure,
    clearHistorianFailureState,
    describeProtectedTailDrainBudgetSkip,
    getHistorianFailureState,
    getOverflowState,
    incrementHistorianFailure,
    isWrapupInProgress,
    loadProtectedTailMeta,
    recordHistorianDrainFailure,
    recordProtectedTailPublicationFloor,
    reserveProtectedTailDrainTokens,
    rollbackProtectedTailDrainReservation,
    setPendingCompactionMarkerState,
} from "../../features/magic-context/storage";
import {
    type HistorianRunInput,
    recordHistorianRun,
    summarizeImportance,
    tallyFactsByCategory,
} from "../../features/magic-context/storage-historian-runs";
import { updateSessionMeta } from "../../features/magic-context/storage-meta";
import { insertPrimerCandidates } from "../../features/magic-context/storage-primers";
import { getLatestHistorianInvocationId } from "../../features/magic-context/storage-subagent-invocations";
import { recoverUnresolvedCompartments } from "../../features/magic-context/store-generation-rebase";
import { insertUserMemoryCandidates } from "../../features/magic-context/user-memory/storage-user-memory";
import { normalizeSDKResponse } from "../../shared";
import { describeError } from "../../shared/error-message";
import { sessionLog } from "../../shared/logger";
import {
    claimOpenCodeDbDiagnosticOnce,
    openCodeDbPathExists,
    resolveOpenCodeDbPath,
} from "../../shared/opencode-db-path";
import { toModelEntry } from "../../shared/resolve-fallbacks";
import { beginSqliteWriterAsync, isTransientSqliteError } from "../../shared/sqlite";
import { logSlowWriteTransaction } from "../../shared/write-transaction-timing";
import { updateCompactionMarkerAfterPublication } from "./compaction-marker-manager";
import { buildCompartmentAgentPrompt, historianSystem } from "./compartment-prompt";
import {
    prepareCompartmentDrops,
    queuePreparedCompartmentDrops,
} from "./compartment-runner-drop-queue";
import {
    configuredHistorianFallbacks,
    resolveHiddenCompletionExecutor,
    runValidatedHistorianPass,
} from "./compartment-runner-historian";
import type {
    HiddenCompartmentRunnerDeps,
    RetainedHistorianChild,
} from "./compartment-runner-types";
import {
    buildHistorianFailureNotice,
    buildHistorianWindowTooSmallNotice,
    buildStoredCompartmentsInvalidNotice,
    HISTORIAN_BOUNDARY_HEALING_SLACK,
    selectHistorianFactsForPublication,
    shouldDiscardLastHistorianCompartment,
    validateChunkCoverage,
    validateStoredCompartments,
} from "./compartment-runner-validation";
import { producerSourceLocalBudget } from "./derive-budgets";
import { resolveHistorianDrainBudgetGeometry } from "./historian-drain-gate";
import {
    clearRepeatedHistorianFailureWarning,
    takeRepeatedHistorianFailureWarning,
} from "./historian-failure-report";
import {
    clearHistorianHistoryWait,
    recordHistorianNoProgress,
    shouldWaitForNewHistorianHistory,
} from "./historian-history-wait";
import {
    describeHistorianPromptTrim,
    fitHistorianPrompt,
    resolveHistorianProducerWindow,
} from "./historian-prompt-fit";
import {
    beginHistorianInputAttempt,
    createHistorianInputCheck,
    HISTORIAN_INPUT_CHANGED,
    type MessageInputDigests,
    retainHistorianInputDigests,
} from "./historian-publication-input";
import {
    finishHistorianPublishStage,
    logWeakTailFactPromotion,
    startHistorianPublishStage,
} from "./historian-publish-stage-logger";
import { openCodeTurnOneAuthorization, scheduleHistorianTurnTwo } from "./historian-turn-two-step";
import { snapTerminalCompartmentToServedRow } from "./host-served-rows";
import { clearInjectionCache } from "./inject-compartments";
import { onNoteTrigger } from "./note-nudger";
import { persistFilteredNoise } from "./persist-filtered-noise";
import {
    fitAtomicHistorianSourceToProducerWindow,
    producerInputTokenLimit,
    producerWindowFailureReason,
} from "./producer-window-guard";
import {
    type BoundarySnapshotValidationResult,
    createDefaultBoundarySnapshotForTests,
    describeBoundaryDiagnostics,
    hasRunnableCompartmentWindow,
    recordHighPressureNoEligibleHead,
    resolveOpenCodeProtectedTailBoundary,
    selectPerRunCap,
    validateBoundarySnapshot,
} from "./protected-tail-boundary";
import {
    type OffThreadBoundaryValidation,
    validateBoundarySnapshotOffThread,
} from "./raw-exact-ordinal-read";
import {
    decodeHistorianChunk,
    encodeHistorianChunk,
    type HistorianReadCause,
    type WireChunk,
} from "./raw-historian-read";
import {
    getRawSessionTagKeysThrough,
    hasRawMessageProvider,
    hasRawSessionMessageById,
    prepareRawSessionOrdinals,
    primeTailRawMessageCache,
    rawMessageWorkerSource,
    readRawSessionMessageOrdinalById,
    readSessionChunk,
    resolveHistorianChunkStart,
    type SessionChunk,
    withRawSessionMessageCache,
} from "./read-session-chunk";
import {
    getMessageTimesFromOpenCodeDb,
    openCodeDbExists,
    withReadOnlySessionDb,
} from "./read-session-db";
import { estimateTokens } from "./read-session-formatting";
import { dropRawSessionOrdinalCheckpoints, RawOrdinalsNotReady } from "./read-session-raw";
import { readEffectiveReferenceCompartments } from "./score-projection";
import { sendStatusNotification } from "./send-session-notification";
import { nonNarrativeStoredGapRanges } from "./stored-compartment-gaps";

export { nonNarrativeStoredGapRanges } from "./stored-compartment-gaps";

const inconsistentProducerWindows = new Set<string>();
function logInconsistentProducerWindowOnce(
    sessionId: string,
    model: string,
    window: number,
    reserve: number,
): void {
    if (inconsistentProducerWindows.has(model)) return;
    inconsistentProducerWindows.add(model);
    sessionLog(
        sessionId,
        `producer window inconsistent for ${model}: window=${window} reserve=${reserve}; sending unguarded`,
    );
}

/** Suppress repeated historian failure notifications — at most once per 60 seconds per session */
const HISTORIAN_ALERT_COOLDOWN_MS = 60 * 1000;

const lastHistorianAlertBySession = new Map<string, number>();
const loggedStoredValidationFailures = new Map<string, Set<string>>();

function logStoredValidationFailureOnce(sessionId: string, error: string): void {
    // Ordinals vary as history changes; the failure class, not its coordinates,
    // determines whether this session has already logged the problem.
    const failureClass = error.split(" ", 2).join(" ");
    const logged = loggedStoredValidationFailures.get(sessionId) ?? new Set<string>();
    if (logged.has(failureClass)) return;
    logged.add(failureClass);
    loggedStoredValidationFailures.set(sessionId, logged);
    sessionLog(sessionId, `historian failure: source=existing-validation reason="${error}"`);
}

/**
 * How long the historian waits before re-checking stored compartments that
 * failed validation with the same error. Those rows only change through a
 * rebuild or a repair, so retrying on every trigger could never succeed.
 */
export const STORED_COMPARTMENT_FAILURE_BACKOFF_MS = 30 * 60 * 1000;

function storedCompartmentFailureBackingOff(
    db: HiddenCompartmentRunnerDeps["db"],
    sessionId: string,
    validationError: string,
    now: number = Date.now(),
): boolean {
    if (getHistorianFailureState(db, sessionId).lastError !== validationError) return false;
    const failedAt = loadProtectedTailMeta(db, sessionId).historianDrainFailureAt;
    return (
        failedAt > 0 && failedAt <= now && now - failedAt < STORED_COMPARTMENT_FAILURE_BACKOFF_MS
    );
}

function shouldSuppressHistorianAlert(sessionId: string): boolean {
    const lastAlert = lastHistorianAlertBySession.get(sessionId);
    if (lastAlert && Date.now() - lastAlert < HISTORIAN_ALERT_COOLDOWN_MS) {
        return true;
    }
    lastHistorianAlertBySession.set(sessionId, Date.now());
    return false;
}

/**
 * Whether a stale-snapshot detail proves the serving thread's ordinal ranks
 * disagree with the exact read on a check that never moves by itself: one of
 * the `offset`, `protectedTailStart` or `eligibleEnd` boundary id checks found
 * a different message id at its ordinal, or the session shrank (deleted rows
 * shift every later ordinal). The `last` id moves every turn as the live tail
 * grows, so a changed last id alone never proves drift. Other stale reasons —
 * stored compartments moved, raw content changed, the model or limit changed
 * — say nothing about the ranks.
 */
export function isServingOrdinalDriftSignal(detail: string | undefined): boolean {
    if (!detail) return false;
    if (detail === "raw message count shrank") return true;
    return /(?:offset|protectedTailStart|eligibleEnd) ordinal \d+ id changed$/.test(detail);
}

/**
 * Refuse only a file-store session (OpenCode 1 reads straight from its store
 * file; provider sessions on OpenCode 2, Pi and in-memory test stores keep
 * no serving-thread ranks) whose stale detail is a drift signal from the
 * check above. Anything else refreshes and adopts as before.
 */
function shouldRefuseStaleSnapshotForDrift(sessionId: string, detail: string | undefined): boolean {
    if (hasRawMessageProvider(sessionId) || !openCodeDbExists()) return false;
    return isServingOrdinalDriftSignal(detail);
}

/**
 * Drop the serving thread's drifted ordinal ranks for a session so the next
 * warm-up rebuilds them from a full scan. Only sessions read straight from
 * the OpenCode 1 store file keep such ranks; provider sessions (OpenCode 2,
 * Pi, in-memory test stores) have nothing to rebuild.
 */
function dropDriftedServingOrdinalRanks(sessionId: string, detail: string): void {
    if (hasRawMessageProvider(sessionId) || !openCodeDbExists()) return;
    withReadOnlySessionDb((reader) => dropRawSessionOrdinalCheckpoints(reader, sessionId));
    sessionLog(
        sessionId,
        `historian: dropped drifted ordinal checkpoints after exact-read disagreement (${detail}); the next run rebuilds them from a full scan`,
    );
}

export interface DanglingPublicationBoundary {
    sequence: number;
    side: "start" | "end";
    messageId: string;
}

/** Re-resolve the message IDs recorded in the historian snapshot immediately before
 * publishing so concurrent history changes cannot persist stale boundaries. */
export function findDanglingPublicationBoundary(
    sessionId: string,
    compartments: ReadonlyArray<{
        sequence: number;
        startMessageId: string;
        endMessageId: string;
    }>,
    messageExists: (sessionId: string, messageId: string) => boolean = hasRawSessionMessageById,
): DanglingPublicationBoundary | null {
    for (const compartment of compartments) {
        if (!messageExists(sessionId, compartment.startMessageId)) {
            return {
                sequence: compartment.sequence,
                side: "start",
                messageId: compartment.startMessageId,
            };
        }
        if (!messageExists(sessionId, compartment.endMessageId)) {
            return {
                sequence: compartment.sequence,
                side: "end",
                messageId: compartment.endMessageId,
            };
        }
    }
    return null;
}

/** Clean up module-level session state on session deletion. */
export function clearHistorianAlertState(sessionId: string): void {
    clearHistorianHistoryWait(sessionId);
    lastHistorianAlertBySession.delete(sessionId);
    loggedStoredValidationFailures.delete(sessionId);
    clearRepeatedHistorianFailureWarning(sessionId);
}

export async function runCompartmentAgent(deps: HiddenCompartmentRunnerDeps): Promise<void> {
    const selectionProjectPath = resolveProjectIdentity(deps.directory ?? process.cwd());
    const harness = deps.hiddenCompletionExecutor?.capabilities.harness ?? "opencode";
    const carrier = deps.hiddenCompletionExecutor ? "hidden-completion" : "opencode-session";
    let authorizationRequest = openCodeTurnOneAuthorization({
        harness,
        carrier,
        model: deps.model ?? deps.fallbackModelId,
        system: historianSystem(true, deps.language),
    });
    const selection = selectTurnOneExecution(deps.db, {
        projectPath: selectionProjectPath,
        request: authorizationRequest,
        override: deps.memoryLifecycleLane,
        turnTwo: deps.historianTurnTwoIsEnabled?.() === false ? "off" : deps.historianTurnTwo,
        twoPass: deps.historianTwoPass,
        canContinue: true,
        validatedProfiles: deps.memoryLifecycleValidatedProfiles,
        trialAuthorization: deps.memoryLifecycleTrialAuthorization,
    });
    const sweep = () =>
        sweepDormantTurnTwo(deps.db, selectionProjectPath, async (id) => {
            const executor = resolveHiddenCompletionExecutor(
                deps.hiddenCompletionExecutor,
                deps.client,
                deps.db,
                deps.directory,
                "historian",
            );
            await executor.close(
                { id, childSessionId: id },
                {
                    promptSettled: true,
                    privacySensitive: false,
                    context: "historian revoked",
                    log: (message) => sessionLog(deps.sessionId, message),
                },
            );
        });
    if (selection.lane === "dormant") await sweep();
    if (selection.refused) return;
    if (shouldSkipHomeProjectMemory(deps.directory ?? process.cwd())) return;
    const {
        client,
        db,
        sessionId,
        historianChunkTokens: providerHistorianChunkTokens,
        directory,
        historianTimeoutMs,
        getNotificationParams,
    } = deps;
    const producerKey =
        (typeof deps.model === "string" ? deps.model : deps.model?.model) ?? deps.fallbackModelId;
    const historianChunkTokens = producerSourceLocalBudget(
        providerHistorianChunkTokens,
        producerKey,
    );
    // A historian run follows a transform pass of the same session, which has
    // already waited for the canonical ordinal warm-up; this wait is normally
    // instant and covers a run started any other way.
    const ordinalsReady = await prepareRawSessionOrdinals(sessionId);
    if (deps.isHistorianInstanceDisposed?.()) {
        updateSessionMeta(db, sessionId, { compartmentInProgress: false });
        return;
    }
    let completedSuccessfully = false;
    let discardedRead = false;
    // Set at COMMIT of the publish transaction. From then on the new compartments are
    // durable and already signaled, so a later throw is a failed side step, not a
    // failed historian run.
    let publishCommitted = false;
    let retainDrainReservationForRetryThrottle = false;
    let issueNotified = false;
    // On an enabled memory-lifecycle lane, the hidden historian child that produced
    // the published turn-one reply stays open so turn two runs in the same session.
    // After publication it is handed to the scheduled turn two; on every other exit
    // `finally` closes it.
    let retainedChild: RetainedHistorianChild | undefined;
    let drainReservation: ReturnType<typeof reserveProtectedTailDrainTokens>["reservation"] = null;

    // historian_runs telemetry (migration v24). Captured across the run and
    // recorded ONCE in `finally` so every exit path (no-op, failure, success) is
    // logged. Best-effort: recordHistorianRun never throws into this path.
    const runStartedAt = Date.now();
    const invocationBaseline = getLatestHistorianInvocationId(db, sessionId);
    const telemetry: Partial<HistorianRunInput> = {
        runKind: "incremental",
        status: "failed", // pessimistic default; overwritten on no-op/success
    };
    const recordTelemetry = (): void => {
        // Link the FK only when a NEW historian invocation was recorded during
        // this run (serialized per session, so the newest > baseline is ours).
        const latest = getLatestHistorianInvocationId(db, sessionId);
        const invocationId =
            latest != null && (invocationBaseline == null || latest > invocationBaseline)
                ? latest
                : null;
        recordHistorianRun(db, {
            sessionId,
            harness: deps.hiddenCompletionExecutor?.capabilities.harness ?? "opencode",
            subagentInvocationId: invocationId,
            runKind: telemetry.runKind ?? "incremental",
            status: telemetry.status ?? "failed",
            failureReason:
                telemetry.failureReason ??
                (telemetry.status === "failed" ? "provider_error" : null),
            chunkStartOrdinal: telemetry.chunkStartOrdinal ?? null,
            chunkEndOrdinal: telemetry.chunkEndOrdinal ?? null,
            unprocessedFrom: telemetry.unprocessedFrom ?? null,
            compartmentsProduced: telemetry.compartmentsProduced ?? 0,
            compartmentIdMin: telemetry.compartmentIdMin ?? null,
            compartmentIdMax: telemetry.compartmentIdMax ?? null,
            factsEmitted: telemetry.factsEmitted ?? 0,
            factsByCategory: telemetry.factsByCategory ?? null,
            factsPromoted: telemetry.factsPromoted ?? 0,
            eventsEmitted: telemetry.eventsEmitted ?? 0,
            eventsPublished: telemetry.eventsPublished ?? 0,
            importanceMin: telemetry.importanceMin ?? null,
            importanceMax: telemetry.importanceMax ?? null,
            importanceAvg: telemetry.importanceAvg ?? null,
            discardedLast: telemetry.discardedLast ?? false,
            legacy: telemetry.legacy ?? false,
        });
        void runStartedAt; // (kept for future duration column; timing lives on the FK row)
    };

    const notifyHistorianIssue = async (message: string): Promise<void> => {
        issueNotified = true;
        if (shouldSuppressHistorianAlert(sessionId)) {
            sessionLog(sessionId, "historian alert suppressed (cooldown):", message.slice(0, 100));
            return;
        }
        await sendStatusNotification(client, sessionId, message, getNotificationParams?.() ?? {});
    };

    /**
     * The notice for a failure this run has just counted: the repeated-failure
     * warning when one is due (it has its own spacing, so the per-failure
     * cooldown does not hold it back), otherwise `notice`.
     */
    const notifyCountedFailure = async (failureCount: number, notice: string): Promise<void> => {
        let warning: string | null = null;
        try {
            warning = takeRepeatedHistorianFailureWarning({
                db,
                sessionId,
                failureCount,
                chunk:
                    telemetry.chunkStartOrdinal != null && telemetry.chunkEndOrdinal != null
                        ? { start: telemetry.chunkStartOrdinal, end: telemetry.chunkEndOrdinal }
                        : undefined,
                // This run writes its run record when it ends, after this notice.
                unrecordedFailures: 1,
            });
        } catch (error) {
            sessionLog(sessionId, "historian repeated-failure warning failed:", error);
        }
        if (!warning) {
            await notifyHistorianIssue(notice);
            return;
        }
        issueNotified = true;
        lastHistorianAlertBySession.set(sessionId, Date.now());
        sessionLog(sessionId, `historian repeated-failure warning sent: count=${failureCount}`);
        await sendStatusNotification(client, sessionId, warning, getNotificationParams?.() ?? {});
    };

    const truncateHistorianInputIfNeeded = (text: string, budget: number): string => {
        if (estimateTokens(text) <= budget) return text;
        let lo = 0;
        let hi = text.length;
        let best = 0;
        const marker = "\n[… tokens truncated by Magic Context to fit the historian window …]";
        while (lo <= hi) {
            const mid = (lo + hi) >> 1;
            if (estimateTokens(text.slice(0, mid) + marker) <= budget) {
                best = mid;
                lo = mid + 1;
            } else {
                hi = mid - 1;
            }
        }
        return text.slice(0, best) + marker;
    };

    const rollbackDrainReservation = (): void => {
        if (drainReservation) {
            rollbackProtectedTailDrainReservation(db, drainReservation);
            drainReservation = null;
        }
    };

    // Exact ordinals that are not ready yet are a normal answer, not a historian
    // failure: this start is skipped without a failure count, notice or backoff,
    // and the next transform pass that fires the trigger starts it again.
    let historianRunStarted = false;
    const deferUntilOrdinalsReady = (reason: string): void => {
        sessionLog(
            sessionId,
            `historian deferred: exact ordinals not ready (${reason}); a later pass starts it again`,
        );
        telemetry.status = "noop";
        telemetry.failureReason = `ordinals_not_ready: ${reason}`;
        rollbackDrainReservation();
    };

    const workerSource = rawMessageWorkerSource(sessionId);
    const worker =
        deps.boundarySnapshot?.mode === "manual-wrapup" ? undefined : workerSource?.historian;
    const isCurrent = () =>
        !deps.isHistorianInstanceDisposed?.() && rawMessageWorkerSource(sessionId) === workerSource;
    const recordDisposedRun = () => {
        telemetry.status = "noop";
        telemetry.failureReason = "hidden_instance_disposed";
    };
    const deferWorkerRead = (reason: string, cause?: HistorianReadCause) => {
        if (!isCurrent() || reason === "cancelled") return;
        worker?.defer(sessionId);
        sessionLog(
            sessionId,
            `historian: off-thread read deferred reason=${reason}${cause ? ` cause=${cause}` : ""}`,
        );
        telemetry.status = "noop";
        telemetry.failureReason = `historian_read_not_ready: ${reason}`;
    };

    updateSessionMeta(db, sessionId, { compartmentInProgress: true });

    try {
        if (!ordinalsReady) {
            deferUntilOrdinalsReady("ordinal warm-up still running");
            return;
        }
        const openCodeDbResolution = resolveOpenCodeDbPath();
        if (!openCodeDbPathExists(openCodeDbResolution) && !hasRawMessageProvider(sessionId)) {
            telemetry.status = "noop";
            telemetry.failureReason = "opencode_db_missing";
            if (claimOpenCodeDbDiagnosticOnce("historian-no-fire", openCodeDbResolution)) {
                sessionLog(
                    sessionId,
                    `historian no-fire: reason=opencode_db_missing path=${openCodeDbResolution.path} source=${openCodeDbResolution.source}`,
                );
            }
            return;
        }
        let priorCompartments = getCompartments(db, sessionId);
        // v2: session facts are no longer read here — the unbounded existing_state
        // dump is gone. Facts dedup against <project-memory> in the prompt instead.

        let existingValidationError = validateStoredCompartments(
            priorCompartments,
            nonNarrativeStoredGapRanges(db, sessionId, priorCompartments),
        );
        // A compartment a store-projection rebase left unresolved keeps stale
        // ordinals that can overlap its neighbour. Stored rows in that state do
        // not change on their own, so this class of failure gets a repair
        // attempt, a notice that names the rebuild, and a backoff.
        const unresolvedInvolved =
            existingValidationError !== null &&
            priorCompartments.some((compartment) => compartment.rebaseStatus === "unresolved");
        if (
            existingValidationError &&
            storedCompartmentFailureBackingOff(db, sessionId, existingValidationError)
        ) {
            // The same stored rows already failed this check recently. Nothing
            // but a rebuild changes them, so re-running now would only repeat
            // the failure and its notice.
            if (unresolvedInvolved) {
                sessionLog(
                    sessionId,
                    `historian no-op: stored compartments still invalid ("${existingValidationError}"); backing off`,
                );
            }
            telemetry.status = "noop";
            telemetry.failureReason = `existing-validation backoff: ${existingValidationError}`;
            return;
        }
        if (unresolvedInvolved && existingValidationError) {
            // The neighbours usually still say where the unresolved row belongs,
            // so place it from them before giving up on the run.
            const recovery = recoverUnresolvedCompartments({
                db,
                sessionId,
                resolveOrdinal: (messageId) =>
                    readRawSessionMessageOrdinalById(sessionId, messageId) ?? undefined,
                reason: `historian pre-run check failed: ${existingValidationError}`,
            });
            if (recovery.rowsRewritten > 0) {
                priorCompartments = getCompartments(db, sessionId);
                existingValidationError = validateStoredCompartments(
                    priorCompartments,
                    nonNarrativeStoredGapRanges(db, sessionId, priorCompartments),
                );
            }
        }
        if (existingValidationError) {
            if (unresolvedInvolved) {
                sessionLog(
                    sessionId,
                    `historian failure: source=existing-validation reason="${existingValidationError}"`,
                );
            } else {
                logStoredValidationFailureOnce(sessionId, existingValidationError);
            }
            // This is a real failure (stored compartments are corrupt) — record
            // it so `doctor --issue` and the >=95% abort path can see it.
            const failCount = incrementHistorianFailure(db, sessionId, existingValidationError);
            telemetry.failureReason = `existing-validation: ${existingValidationError}`;
            retainDrainReservationForRetryThrottle = true;
            if (unresolvedInvolved) {
                // Record the failure time like any other permanent historian
                // failure, which is also what the backoff above measures from.
                await notifyCountedFailure(failCount, buildStoredCompartmentsInvalidNotice());
            } else {
                await notifyCountedFailure(
                    failCount,
                    buildHistorianFailureNotice(failCount, existingValidationError),
                );
            }
            return;
        }

        // On OpenCode 1 the next chunk continues after the last summarized
        // message id, so a stored end_message number that drifted below its id
        // can neither skip nor repeat a message. Provider sessions, and an id
        // a revert removed, keep the stored number, as before. The
        // id read can outrun a cold or just-rebuilt rank cache and defer like
        // any other unreadable ordinal.
        let offset: number;
        try {
            offset = resolveHistorianChunkStart(
                sessionId,
                priorCompartments[priorCompartments.length - 1] ?? null,
            );
        } catch (error) {
            if (error instanceof RawOrdinalsNotReady) {
                deferUntilOrdinalsReady("chunk start unreadable");
                return;
            }
            throw error;
        }

        const initialBoundary =
            deps.boundarySnapshot ??
            (process.env.NODE_ENV === "test"
                ? createDefaultBoundarySnapshotForTests(sessionId)
                : null);
        if (!initialBoundary) {
            telemetry.failureReason = "missing protected-tail boundary snapshot";
            sessionLog(
                sessionId,
                "historian no-op: missing protected-tail boundary snapshot from trigger decision",
            );
            rollbackDrainReservation();
            return;
        }
        let boundarySnapshot = initialBoundary;
        let validation: BoundarySnapshotValidationResult = { ok: true };
        let useFallback = worker?.useFallback(sessionId) ?? false;
        if (useFallback) {
            sessionLog(
                sessionId,
                "historian: off-thread read deferred three times without progress; reading on the serving thread for this run",
            );
        }
        if (worker && deps.isHistorianInstanceDisposed?.()) {
            recordDisposedRun();
            return;
        }
        if ((!worker || useFallback) && boundarySnapshot.rawRangeFingerprint.length > 0) {
            // The exact id reads scan the session up to each checked ordinal, so
            // they run on a worker; this run waits for them without blocking the
            // thread that serves every session.
            // The serving-thread count and fingerprint reads run the rank
            // extension above; when that extension just dropped drifted ranks
            // they defer until the rebuild lands instead of answering half.
            let checked: OffThreadBoundaryValidation;
            try {
                const args = {
                    db,
                    snapshot: boundarySnapshot,
                    currentContextLimit: deps.currentContextLimit ?? boundarySnapshot.contextLimit,
                };
                checked =
                    useFallback || (workerSource?.historian && !worker)
                        ? { kind: "validated", result: validateBoundarySnapshot(args) }
                        : await validateBoundarySnapshotOffThread(args);
            } catch (error) {
                if (error instanceof RawOrdinalsNotReady) {
                    deferUntilOrdinalsReady("boundary validation unreadable");
                    return;
                }
                throw error;
            }
            if (deps.isHistorianInstanceDisposed?.()) {
                telemetry.status = "noop";
                telemetry.failureReason = "hidden_instance_disposed";
                return;
            }
            if (checked.kind === "not-ready") {
                deferUntilOrdinalsReady(`boundary validation ${checked.reason}`);
                return;
            }
            validation = checked.result;
        }
        // Direct callers may not have the transform's host-resolved directory.
        const parentSessionResponse = await client?.session
            .get({ path: { id: sessionId } })
            .catch(() => null);
        const parentSession = normalizeSDKResponse(
            parentSessionResponse,
            null as { directory?: string } | null,
            { preferResponseOnMissingData: true },
        );
        const sessionDirectory = parentSession?.directory ?? directory;
        let projectPath = "";
        let memoryOwnerAvailable = true;
        try {
            projectPath =
                ("projectIdentity" in deps
                    ? deps.projectIdentity
                    : await resolveSessionProjectIdentity(
                          sessionId,
                          sessionDirectory || process.cwd(),
                          { db },
                      )) ?? "";
        } catch (error) {
            if (!(error instanceof UnprovenCachedProjectOwnerError)) throw error;
            // Pause memory, not history compaction, when the cached memory block's
            // owner cannot be proven. The current directory cannot prove who owned it.
            memoryOwnerAvailable = false;
            sessionLog(
                sessionId,
                "historian memory paused: reason=unproven_cached_project_owner; compartments publish without memory reads, extraction or promotion",
            );
        }
        const memoryEnabled = deps.memoryEnabled !== false && memoryOwnerAvailable;
        const userObservationsRequested = memoryOwnerAvailable
            ? deps.userObservationsRequested
            : false;
        // On an `enabled` turn-one lane (see `TurnOneLane`) with memory on, the
        // historian gets no project-memory block and anchors every fact to its source
        // lines; the anchor is stored with the fact's candidate row, and a later
        // reconcile step compares the fact with existing memory instead.
        // The worker verifies the offset identity before any prompt is sent.
        // Do not open the host page on the serving thread just to key retries.
        const firstMessageId = worker
            ? initialBoundary.offset === offset
                ? initialBoundary.offsetMessageId
                : null
            : selection.lane === "enabled"
              ? readSessionChunk(sessionId, Number.MAX_SAFE_INTEGER, offset, offset + 1).lines[0]
                    ?.messageId
              : undefined;
        let counterKey = turnOneCounterKey(
            authorizationRequest,
            sessionId,
            firstMessageId ?? `ordinal:${offset}`,
        );
        const turnOneLane =
            readTurnOneFailureCount(db, selectionProjectPath, counterKey) >= 3
                ? "dormant"
                : selection.lane;
        if (turnOneLane === "dormant" && deps.memoryLifecycleTrialAuthorization) {
            telemetry.status = "noop";
            telemetry.failureReason = "turn_one_budget_exhausted";
            return;
        }
        if (turnOneLane === "dormant" && selection.lane === "enabled") await sweep();
        const anchoredFacts = turnOneLane === "enabled" && memoryEnabled;
        const selectChunk = async () => {
            let retriedWorkerSnapshot = false;
            for (;;) {
                // Refuse only a drifted OpenCode 1 file-store snapshot: when the exact
                // read disagrees on a check that never moves by itself (`offset`,
                // `protectedTailStart` or `eligibleEnd`, or a shrunk count), the
                // serving-thread ranks are wrong, so a refreshed snapshot would carry
                // the same wrong numbers. The chunk already continues after the stored
                // end id in the chunk reader's own coordinates, so ending this run
                // without publishing loses nothing: the ranks rebuild and the next
                // trigger retries. Every other stale snapshot — a `last` id that moves
                // every turn, stored compartments that moved, changed content —
                // refreshes and adopts below as before.
                if (
                    !validation.ok &&
                    validation.reason === "stale_snapshot" &&
                    shouldRefuseStaleSnapshotForDrift(sessionId, validation.detail)
                ) {
                    dropDriftedServingOrdinalRanks(
                        sessionId,
                        validation.detail ?? validation.reason ?? "stale_snapshot",
                    );
                    sessionLog(
                        sessionId,
                        `historian: refusing to publish over a stale protected-tail snapshot (was: ${validation.detail ?? "stale"}); ending the run without publishing`,
                    );
                    telemetry.status = "noop";
                    telemetry.failureReason = "stale_snapshot";
                    rollbackDrainReservation();
                    return;
                }
                // In an active session the protected tail's newest message changes every
                // turn (a fresh user/assistant message lands), so a snapshot captured at
                // trigger time goes stale on the "last ordinal id" check by the time the
                // historian actually runs — even though the ELIGIBLE HEAD (offset →
                // eligibleEnd) it would compact is untouched. Left as-is the runner no-ops
                // forever while the trigger refires each turn, and queued drop ops starve
                // (observed in production: 27 consecutive stale-snapshot no-ops, 179
                // pending drops, zero reduction). Re-resolve the boundary ONCE from the
                // CURRENT session state and adopt the fresh snapshot when it still exposes
                // a runnable head. This does NOT weaken the protected-tail guarantee: the
                // refreshed snapshot recomputes protectedTailStart/eligibleEnd from the
                // live messages, so the head can never include a message that now belongs
                // to the current protected tail.
                if (!validation.ok && validation.reason === "stale_snapshot") {
                    const refreshedBoundary = deps.refreshBoundarySnapshot
                        ? deps.refreshBoundarySnapshot(boundarySnapshot, validation)
                        : resolveOpenCodeProtectedTailBoundary({
                              db,
                              sessionId,
                              mode: "incremental-runner",
                              contextLimit:
                                  deps.currentContextLimit ?? boundarySnapshot.contextLimit,
                              executeThresholdPercentage:
                                  boundarySnapshot.executeThresholdPercentage,
                              usage: {
                                  percentage: boundarySnapshot.usagePercentage,
                                  inputTokens: boundarySnapshot.usageInputTokens,
                              },
                              usageSource: boundarySnapshot.usageSource,
                              emergencyTailScale: boundarySnapshot.emergencyTailScale,
                              // Honour exactly the trigger's one-pass floor lift for this run;
                              // the protected tail is still recomputed from live messages.
                              liftLivePromptFloor: boundarySnapshot.liftLivePromptFloor === true,
                          });
                    const refreshed = refreshedBoundary
                        ? {
                              ...refreshedBoundary,
                              recovery: boundarySnapshot.recovery || deps.forceDrainQuota,
                          }
                        : null;
                    if (refreshed && hasRunnableCompartmentWindow(refreshed)) {
                        sessionLog(
                            sessionId,
                            `historian: refreshed stale protected-tail snapshot at run time (was: ${validation.detail ?? "stale"}) — eligible head ${refreshed.offset}-${refreshed.eligibleEndOrdinal - 1}`,
                        );
                        boundarySnapshot = refreshed;
                        validation = { ok: true };
                    }
                }
                if (!validation.ok) {
                    sessionLog(
                        sessionId,
                        `historian no-op: stale protected-tail snapshot (${validation.detail ?? validation.reason ?? "unknown"})`,
                    );
                    telemetry.status = "noop";
                    telemetry.failureReason = "stale_snapshot";
                    rollbackDrainReservation();
                    return;
                }

                const protectedTailStart = Math.min(
                    boundarySnapshot.protectedTailStart,
                    boundarySnapshot.rawMessageCountAtTrigger + 1,
                );
                const eligibleEndOrdinal = Math.min(
                    boundarySnapshot.eligibleEndOrdinal,
                    protectedTailStart,
                );
                if (protectedTailStart <= offset || eligibleEndOrdinal <= offset) {
                    sessionLog(
                        sessionId,
                        `historian no-op: protectedTailStart=${protectedTailStart} eligibleEnd=${eligibleEndOrdinal} <= offset=${offset} — nothing to compact; ${describeBoundaryDiagnostics(boundarySnapshot)}`,
                    );
                    if (
                        boundarySnapshot.usagePercentage < 80 &&
                        !boundarySnapshot.emergencyTailScale
                    ) {
                        if (!isWrapupInProgress(db, sessionId))
                            clearEmergencyRecovery(db, sessionId);
                    } else {
                        const count = recordHighPressureNoEligibleHead(db, boundarySnapshot);
                        sessionLog(
                            sessionId,
                            `historian high-pressure no-op: recovery remains armed (noEligibleHeadCount=${count})`,
                        );
                    }
                    // Tail is exhausted — nothing left to drain, so the emergency catch-up
                    // latch has done its job. Clear it so a high irreducible floor can't keep
                    // it armed and later bypass the steady-state throttle for fresh tail.
                    clearEmergencyDrainLatch(db, sessionId);
                    telemetry.status = "noop";
                    telemetry.failureReason = "nothing to compact before protected tail";
                    rollbackDrainReservation();
                    return;
                }

                // Size the prompt to the producer model before reserving drain budget or
                // reading the chunk: the fixed prompt parts and the output reserve come off
                // the window first, and the chunk gets what is left.
                const configuredFallbacks = configuredHistorianFallbacks({
                    model: deps.model,
                    fallbackModels: deps.fallbackModels,
                });
                const configuredPrimary = toModelEntry(deps.model)?.model;
                const firstModel = configuredPrimary ?? deps.fallbackModelId;
                const firstWindow = resolveHistorianProducerWindow(
                    firstModel,
                    deps.historianMaxOutputTokens,
                    deps.historianContextLimit,
                    configuredFallbacks !== undefined,
                );
                // Every configured attempt sends this same prompt, so size it for each
                // of their windows too, resolved as their pre-send check resolves them.
                const fallbackKeys = configuredFallbacks
                    ? configuredFallbacks.map((entry) => entry.model)
                    : (deps.fallbackModels ?? [])
                          .map((entry) => toModelEntry(entry)?.model)
                          .filter(
                              (key): key is string => typeof key === "string" && key !== firstModel,
                          );
                const fallbackWindows = fallbackKeys.map((key) =>
                    resolveHistorianProducerWindow(
                        key,
                        deps.historianMaxOutputTokens,
                        undefined,
                        configuredFallbacks !== undefined,
                    ),
                );
                const promptFit = fitHistorianPrompt({
                    window: firstWindow,
                    fallbackWindows,
                    skipUnfitCandidates: configuredFallbacks !== undefined,
                    deferHintSkips: true,
                    systemPrompt: historianSystem(turnOneLane === "enabled", deps.language),
                    requestedChunkTokens: historianChunkTokens,
                    sessionId,
                    chunkStart: Math.max(1, offset),
                    lastOrdinal: eligibleEndOrdinal - 1,
                    sessionCompartments: readEffectiveReferenceCompartments(
                        db,
                        sessionId,
                        priorCompartments,
                    ),
                    // An anchored-facts run gets no memory block (see `anchoredFacts` above);
                    // otherwise the summarizer sees the memories the main session's memory
                    // budget selects for this project.
                    ...(anchoredFacts || !projectPath || deps.memoryProjectPath === null
                        ? { memories: [] }
                        : { memoryProject: { db, projectPath } }),
                    memoryInjectionBudgetTokens: deps.memoryInjectionBudgetTokens,
                    memoryEnabled,
                    anchoredFacts,
                    userObservationsRequested,
                });
                if (!promptFit.ok) {
                    telemetry.failureReason = promptFit.reason;
                    if (getHistorianFailureState(db, sessionId).lastError === promptFit.reason) {
                        // The same model and window already failed this way. Nothing but a
                        // model, window or instruction change alters the reason, so running
                        // again would only repeat the failure and its notice.
                        telemetry.status = "noop";
                        sessionLog(
                            sessionId,
                            `historian no-op: prompt still cannot fit the historian model (${promptFit.reason}); waiting for a model or window change`,
                        );
                        return;
                    }
                    sessionLog(
                        sessionId,
                        `historian failure: source=prompt-fit reason="${promptFit.reason}"`,
                    );
                    const failCount = incrementHistorianFailure(db, sessionId, promptFit.reason);
                    retainDrainReservationForRetryThrottle = true;
                    await notifyCountedFailure(failCount, buildHistorianWindowTooSmallNotice());
                    return;
                }
                const producerWindow =
                    [firstWindow, ...fallbackWindows].find(
                        (_, index) => !promptFit.skipped?.has(index),
                    ) ?? firstWindow;
                const producerModel = producerWindow.modelKey;
                const producerContext = producerWindow.contextLimitTokens;
                const producerLimits = { input: producerWindow.inputLimitTokens };
                const producerReserve = producerWindow.maxOutputTokens;
                const chunkTokens = promptFit.chunkTokens;
                if (promptFit.trimmed || chunkTokens < historianChunkTokens) {
                    sessionLog(
                        sessionId,
                        `historian prompt fit: sized to ${producerModel ?? "unknown"} (${describeHistorianPromptTrim(promptFit)}; requestedChunkTokens=${historianChunkTokens})`,
                    );
                }

                if (
                    !deps.forceDrainQuota &&
                    shouldWaitForNewHistorianHistory(boundarySnapshot, {
                        emergency: getOverflowState(db, sessionId).needsEmergencyRecovery,
                    })
                ) {
                    telemetry.status = "noop";
                    telemetry.failureReason = "waiting for new history after no forward progress";
                    sessionLog(
                        sessionId,
                        "historian no-op: waiting for new history after no forward progress",
                    );
                    return;
                }
                const usagePercentage =
                    deps.drainBudgetUsagePercentage ?? boundarySnapshot.usagePercentage;
                const { usable, perRunCap } =
                    deps.drainBudgetUsagePercentage === undefined
                        ? {
                              usable: Math.max(
                                  1,
                                  Math.round(
                                      (boundarySnapshot.contextLimit *
                                          boundarySnapshot.executeThresholdPercentage) /
                                          100,
                                  ),
                              ),
                              perRunCap: selectPerRunCap(boundarySnapshot),
                          }
                        : resolveHistorianDrainBudgetGeometry({
                              ...boundarySnapshot,
                              usagePercentage,
                          });
                const reserve = deps.forceDrainQuota
                    ? { ok: true as const, reservation: null }
                    : reserveProtectedTailDrainTokens({
                          db,
                          sessionId,
                          runId: crypto.randomUUID(),
                          trueRawTokens: boundarySnapshot.summaryRemovedEligibleTokens,
                          usagePercentage,
                          providerRecovery: deps.drainBudgetUsagePercentage !== undefined,
                          usable,
                          perRunCap,
                          executeThresholdPercentage: boundarySnapshot.executeThresholdPercentage,
                      });
                if (!reserve.ok) {
                    if (deps.reportDrainSkip && reserve.drainSkip)
                        deps.reportDrainSkip(reserve.drainSkip);
                    else sessionLog(sessionId, describeProtectedTailDrainBudgetSkip(reserve));
                    telemetry.status = "noop";
                    telemetry.failureReason = "internal protected-tail drain budget spent";
                    return;
                }
                drainReservation = reserve.reservation;

                const chunkOptions = {
                    expandTools: deps.historianExpandTools,
                    captureInputDigests: true,
                    singleMessageLines: turnOneLane === "enabled",
                };
                let chunk: SessionChunk;
                if (worker && workerSource && !useFallback) {
                    const lastEnd = getLastCompartmentEndMessage(db, sessionId);
                    const lastEndId = getLastCompartmentEndMessageId(db, sessionId);
                    const answer = await worker.read(
                        workerSource.path,
                        sessionId,
                        {
                            kind: "validated-chunk",
                            snapshot: boundarySnapshot,
                            offset,
                            currentContextLimit:
                                deps.currentContextLimit ?? boundarySnapshot.contextLimit,
                            args: [chunkTokens, offset, eligibleEndOrdinal, chunkOptions],
                        },
                        isCurrent,
                    );
                    if (!isCurrent()) {
                        discardedRead = true;
                        return;
                    }
                    if (answer.kind === "not-ready") {
                        deferWorkerRead(answer.reason, answer.cause);
                        return;
                    }
                    if (answer.kind !== "validated-chunk") {
                        deferWorkerRead("worker-failed", "crash");
                        return;
                    }
                    if (
                        lastEnd !== getLastCompartmentEndMessage(db, sessionId) ||
                        lastEndId !== getLastCompartmentEndMessageId(db, sessionId)
                    ) {
                        sessionLog(
                            sessionId,
                            "historian: off-thread read deferred reason=source-changed",
                        );
                        telemetry.status = "noop";
                        telemetry.failureReason = "source-changed";
                        return;
                    }
                    if ("result" in answer) {
                        rollbackDrainReservation();
                        validation = answer.result;
                        if (validation.reason === "stale_snapshot") {
                            if (retriedWorkerSnapshot) {
                                useFallback = true;
                                validation = validateBoundarySnapshot({
                                    db,
                                    snapshot: boundarySnapshot,
                                    currentContextLimit:
                                        deps.currentContextLimit ?? boundarySnapshot.contextLimit,
                                });
                            }
                            retriedWorkerSnapshot = true;
                        }
                        continue;
                    }
                    chunk = decodeHistorianChunk(answer.chunk);
                    worker.progress(sessionId);
                } else {
                    const readChunk = () =>
                        readSessionChunk(
                            sessionId,
                            chunkTokens,
                            offset,
                            eligibleEndOrdinal,
                            chunkOptions,
                        );
                    chunk = useFallback
                        ? withRawSessionMessageCache(() => {
                              primeTailRawMessageCache({
                                  sessionId,
                                  lastCompartmentEnd: offset - 1,
                                  anchorMessageId: getLastCompartmentEndMessageId(db, sessionId),
                                  throughOrdinal: eligibleEndOrdinal - 1,
                              });
                              return readChunk();
                          })
                        : readChunk();
                }
                return {
                    chunk,
                    eligibleEndOrdinal,
                    promptFit,
                    producerModel,
                    producerContext,
                    producerLimits,
                    producerReserve,
                    chunkTokens,
                    configuredFallbacks,
                    perRunCap,
                    producerWindow,
                    firstWindow,
                };
            }
        };
        const selectedChunk = await selectChunk();
        if (!selectedChunk) return;
        if (worker && !isCurrent()) {
            discardedRead = true;
            return;
        }
        let { chunk } = selectedChunk;
        const {
            eligibleEndOrdinal,
            promptFit,
            producerModel,
            producerContext,
            producerLimits,
            producerReserve,
            chunkTokens,
            configuredFallbacks,
            perRunCap,
            producerWindow,
            firstWindow,
        } = selectedChunk;
        const forceKeepLastCompartmentForChunk =
            deps.forceKeepLastCompartment === true && !chunk.hasMore;
        telemetry.chunkStartOrdinal = chunk.startIndex;
        telemetry.chunkEndOrdinal = chunk.endIndex;
        deps.onChunkSelected?.({ start: chunk.startIndex, end: chunk.endIndex });
        if (!chunk.text || chunk.messageCount === 0) {
            if (persistFilteredNoise(db, sessionId, chunk, eligibleEndOrdinal)) {
                telemetry.status = "noop";
                telemetry.failureReason = "filtered noise skipped";
                telemetry.chunkEndOrdinal = eligibleEndOrdinal - 1;
                rollbackDrainReservation();
                return;
            }
            sessionLog(
                sessionId,
                `historian no-op: chunk empty after filtering (messageCount=${chunk.messageCount}, textLen=${chunk.text?.length ?? 0}) range=${offset}-${eligibleEndOrdinal - 1}`,
            );
            if (boundarySnapshot.usagePercentage < 80 && !boundarySnapshot.emergencyTailScale) {
                if (!isWrapupInProgress(db, sessionId)) clearEmergencyRecovery(db, sessionId);
            } else {
                recordHighPressureNoEligibleHead(db, boundarySnapshot);
            }
            // Eligible head produced no compactable chunk — treat as tail-exhausted
            // and clear the catch-up latch (see the protected-tail no-op above).
            clearEmergencyDrainLatch(db, sessionId);
            telemetry.status = "noop";
            telemetry.failureReason = "chunk empty after filtering";
            rollbackDrainReservation();
            return;
        }
        const fittedAtomicSource =
            chunk.oversizeAtomicUnit && turnOneLane !== "enabled"
                ? fitAtomicHistorianSourceToProducerWindow({
                      text: chunk.text,
                      resultBoundaries: chunk.toolResultBoundaries,
                      contextLimitTokens: producerContext,
                      inputLimitTokens: producerLimits.input,
                      maxOutputTokens: producerReserve,
                      maxSourceTokens: promptFit.roomTokens,
                  })
                : null;
        const chunkText =
            turnOneLane === "enabled"
                ? chunk.text
                : chunk.oversizeAtomicUnit
                  ? (fittedAtomicSource?.text ?? chunk.text)
                  : truncateHistorianInputIfNeeded(chunk.text, chunkTokens);
        const producerSourceTokens = estimateTokens(chunkText);
        if (boundarySnapshot.oversizeAtomicUnit || chunk.oversizeAtomicUnit) {
            sessionLog(
                sessionId,
                `historian oversize admission: range=${chunk.startIndex}-${chunk.endIndex} rawComponentTokens=${boundarySnapshot.diagnostics?.head.completedFence.tokenMass ?? "unknown"} perRunCap=${perRunCap} producerSourceTokens=${producerSourceTokens} historianChunkTokens=${chunkTokens}; ${describeBoundaryDiagnostics(boundarySnapshot)}`,
            );
        }
        if (fittedAtomicSource && fittedAtomicSource.removedTokens > 0) {
            sessionLog(
                sessionId,
                `historian pathological component split: range=${chunk.startIndex}-${chunk.endIndex} resultBoundary=${fittedAtomicSource.splitBoundaryOrdinal ?? "midpoint"} removedTokens=${fittedAtomicSource.removedTokens} producerSourceTokens=${producerSourceTokens} producerInputLimitTokens=${fittedAtomicSource.producerInputLimitTokens ?? "unknown"}`,
            );
        }
        const producerWindowFailure = producerWindowFailureReason({
            producerSourceTokens,
            contextLimitTokens: producerContext,
            inputLimitTokens: producerLimits.input,
            maxOutputTokens: producerReserve,
        });
        if (
            deps.historianContextLimit !== undefined &&
            producerWindow === firstWindow &&
            producerInputTokenLimit(producerContext, producerReserve, producerLimits.input) ===
                undefined
        ) {
            logInconsistentProducerWindowOnce(
                sessionId,
                producerModel ?? "unknown",
                deps.historianContextLimit,
                producerReserve,
            );
        }
        if (producerWindowFailure) {
            telemetry.failureReason = producerWindowFailure;
            rollbackDrainReservation();
            sessionLog(
                sessionId,
                `historian oversize admission refused before spawn: ${producerWindowFailure}`,
            );
            return;
        }
        if (chunkText !== chunk.text) {
            sessionLog(
                sessionId,
                `historian pre-flight: truncated formatted input for ${chunk.startIndex}-${chunk.endIndex} to fit ${chunkTokens} tokens`,
            );
        }

        const chunkCoverageError = validateChunkCoverage(chunk);
        if (chunkCoverageError) {
            telemetry.failureReason = `chunk-coverage: ${chunkCoverageError}`;
            sessionLog(
                sessionId,
                `historian failure: source=chunk-coverage reason="${chunkCoverageError}" chunkRange=${chunk.startIndex}-${chunk.endIndex}`,
            );
            // Record this so `doctor --issue` reports it and `>=95%` abort
            // can react. Previously this path was silent (no failure count,
            // recovery flag unchanged), making the loop bug invisible in
            // diagnostics.
            const failCount = incrementHistorianFailure(db, sessionId, chunkCoverageError);
            await notifyCountedFailure(
                failCount,
                buildHistorianFailureNotice(failCount, chunkCoverageError),
            );
            rollbackDrainReservation();
            return;
        }

        // The chunk is ready to send. Keep the active-run registration past this
        // point; a pass that found no chunk must not hold the pending-op drain.
        historianRunStarted = true;
        deps.onHistorianRunStarted?.();
        if (deps.recoveryTriggerReason) {
            sessionLog(
                sessionId,
                `historian recovery fire: admittedBy=${deps.recoveryTriggerReason} trueRawTokens=${boundarySnapshot.trueRawEligibleTokens} formattedChunkTokens=${chunk.tokenEstimate}`,
            );
        }

        // v2 bounded reference model (replaces the unbounded existing_state dump):
        //   - 3 session-stable seeds + 3 diverse older + 4 recent session compartments
        //     (no embedding at historian time). Only seeds and diverse references
        //     show scores, preventing recent-score anchoring in one-compartment runs.
        //   - <project-memory> for fact dedup, rendered id-free because the
        //     historian dedups by content and never addresses a memory by id.
        //     Byte-parity with the Rust port is pinned by the historian prompt
        //     golden.
        // The prompt fit above rendered these blocks, trimmed if the producer
        // window needed room for the chunk.
        const prompt =
            buildCompartmentAgentPrompt({
                seedExamples: promptFit.seedExamples,
                sessionReferences: promptFit.sessionReferences,
                projectMemory: anchoredFacts ? "" : promptFit.projectMemory,
                inputSource: `Messages ${chunk.startIndex}-${chunk.endIndex}:\n\n${chunkText}`,
                memoryEnabled,
                anchoredFacts,
                userObservationsRequested,
            }) + (turnOneLane === "enabled" ? `\n\n${authorizationRequest.formatInstruction}` : "");

        // Persist turn one's send record, with the publication id the compartment
        // transaction will commit under, before dispatching the historian. A run that
        // fails before publishing leaves the id for the session's next run, so one
        // chunk's candidates and activity are published under one id however many
        // sends it takes.
        const publicationProjectPath = projectPath;
        let turnOneSend: TurnOneSend;
        try {
            turnOneSend = allocateTurnOneSend(db, {
                projectPath: publicationProjectPath,
                sessionId,
                harness: deps.hiddenCompletionExecutor?.capabilities.harness ?? "opencode",
                carrier: deps.hiddenCompletionExecutor ? "hidden-completion" : "opencode-session",
                lane: turnOneLane,
                chunkStart: chunk.startIndex,
                chunkEnd: chunk.endIndex,
            });
            if (turnOneLane === "enabled" && !turnOneSend.recovery) {
                persistTurnOneAuthorization(db, turnOneSend.stageKey, authorizationRequest);
                db.prepare(
                    "UPDATE memory_stage_attempts SET request_json=json_set(request_json,'$.prompt',?,'$.chunk',json(?)) WHERE stage_key=?",
                ).run(
                    prompt,
                    JSON.stringify(encodeHistorianChunk(chunk, true)),
                    turnOneSend.stageKey,
                );
            }
            if (turnOneSend.recovery) {
                const stored = db
                    .prepare("SELECT request_json FROM memory_stage_attempts WHERE stage_key=?")
                    .get(turnOneSend.stageKey) as { request_json: string };
                const request = JSON.parse(stored.request_json);
                authorizationRequest = request;
                const saved = request.chunk as WireChunk;
                if (!Array.isArray(saved.inputDigests)) {
                    // Older attempts saved the rendered transcript without a digest map.
                    // Only use fresh digests when the selected range and its text agree.
                    if (
                        saved.startIndex !== chunk.startIndex ||
                        saved.endIndex !== chunk.endIndex ||
                        saved.text !== chunk.text
                    ) {
                        telemetry.status = "noop";
                        telemetry.failureReason = HISTORIAN_INPUT_CHANGED;
                        return;
                    }
                    saved.inputDigests = chunk.inputDigests && [...chunk.inputDigests];
                    saved.printedBlocks ??= chunk.printedBlocks;
                }
                chunk = decodeHistorianChunk(saved);
                counterKey = turnOneCounterKey(
                    authorizationRequest,
                    sessionId,
                    chunk.lines[0]?.messageId ?? `ordinal:${chunk.startIndex}`,
                );
            }
        } catch (error) {
            if (!isTransientSqliteError(error)) throw error;
            // The store stayed busy past its timeout before anything was sent. This
            // is contention, not a historian failure: skip the run without touching
            // the failure count or its backoff, release the drain budget, and let the
            // next trigger try again.
            telemetry.status = "noop";
            telemetry.failureReason = "turn_one_send_store_busy";
            sessionLog(
                sessionId,
                `historian skipped: store busy while recording turn one's send (${describeError(error).brief}); retrying on the next trigger`,
            );
            rollbackDrainReservation();
            return;
        }

        // Defensive: use MAX(sequence) + 1 rather than .length. These only
        // differ when the current DB state has a gap or non-zero-indexed
        // sequences (e.g., from an older partial recomp that wrote off-by-one
        // sequences). Using .length would pick a sequence that collides with
        // an existing row and trigger "UNIQUE constraint failed:
        // compartments.session_id, compartments.sequence" on insert.
        const maxExistingSequence = priorCompartments.reduce(
            (max, c) => (c.sequence > max ? c.sequence : max),
            -1,
        );
        const sequenceOffset = priorCompartments.length === 0 ? 0 : maxExistingSequence + 1;

        retainDrainReservationForRetryThrottle = true;
        if (!deps.forceDrainQuota) {
            shouldWaitForNewHistorianHistory(boundarySnapshot, {
                emergency: getOverflowState(db, sessionId).needsEmergencyRecovery,
                claim: true,
            });
        }
        const countInputMismatch = beginHistorianInputAttempt(db, sessionId, "incremental");
        const reportInputMismatch = async (reason: string): Promise<void> => {
            const failed = countInputMismatch();
            telemetry.status = failed ? "failed" : "noop";
            telemetry.failureReason = reason;
            if (failed) {
                retainDrainReservationForRetryThrottle = true;
                const failCount = incrementHistorianFailure(db, sessionId, reason);
                await notifyCountedFailure(
                    failCount,
                    buildHistorianFailureNotice(failCount, reason),
                );
            }
        };
        const validatedPass = await runValidatedHistorianPass({
            client,
            hiddenCompletionExecutor: deps.hiddenCompletionExecutor,
            db,
            parentSessionId: sessionId,
            sessionDirectory,
            prompt,
            chunk,
            priorCompartments,
            sequenceOffset,
            dumpLabelBase: `incremental-${sessionId}-${chunk.startIndex}-${chunk.endIndex}`,
            timeoutMs: historianTimeoutMs,
            maxOutputTokens: deps.historianMaxOutputTokens,
            model: deps.model,
            fallbackModelId: deps.fallbackModelId,
            fallbackModels: deps.fallbackModels,
            windowDecisions: configuredFallbacks ? promptFit : undefined,
            twoPass: deps.historianTwoPass,
            language: deps.language,
            retainChild: anchoredFacts,
            turnTwoEnabled: turnOneLane === "enabled",
            turnOneStageKey: turnOneLane === "enabled" ? turnOneSend.stageKey : undefined,
            recoverTurnOne: turnOneSend.recovery,
        });
        retainedChild = validatedPass.ok ? validatedPass.retainedChild : undefined;
        if (turnOneLane === "enabled" && validatedPass.reportedProfile) {
            const frozen = db
                .prepare(
                    "SELECT reported_profile_json FROM memory_stage_attempts WHERE stage_key=?",
                )
                .get(turnOneSend.stageKey) as { reported_profile_json: string | null };
            if (!frozen.reported_profile_json)
                freezeTurnOneProfile(db, turnOneSend.stageKey, validatedPass.reportedProfile);
        }
        if (
            turnOneLane === "enabled" &&
            (deps.historianTurnTwo === "off" || deps.historianTurnTwoIsEnabled?.() === false)
        ) {
            await sweep();
            return;
        }
        // A plugin reload disposes the instance and cancels the run in flight.
        // That says nothing about the model or the summary: no failure is
        // counted, no backoff starts and the reserved range is released. The
        // next trigger can recover a persisted send before trying again.
        if (!validatedPass.ok && validatedPass.failureReason === "hidden_instance_disposed") {
            telemetry.status = "noop";
            telemetry.failureReason = validatedPass.failureReason;
            retainDrainReservationForRetryThrottle = false;
            sessionLog(
                sessionId,
                "historian run cancelled because the plugin instance was reloaded; the next trigger will retry it",
            );
            return;
        }
        // The check that runs right before each send can still refuse a prompt
        // that passed the sizing above. Count that as a failed pass and keep
        // the retry throttle, like any other failure.
        if (!validatedPass.ok) {
            if (
                validatedPass.failureReason !== "outcome_unknown" &&
                validatedPass.failureReason !== "carrier_expired"
            )
                db.prepare(
                    "UPDATE memory_stage_attempts SET state='dispatched' WHERE stage_key=? AND state='replied'",
                ).run(turnOneSend.stageKey);
            if (turnOneLane === "enabled" && validatedPass.failureReason === "parse_failed")
                recordTurnOneCounter(db, {
                    projectPath: publicationProjectPath,
                    key: counterKey,
                    harness,
                    carrier,
                    state: "parse_failed",
                });
            // Always track historian failures regardless of usage percentage.
            // The emergency abort path at 95% checks failureCount > 0, so failures
            // at any pressure level must be recorded.
            sessionLog(
                sessionId,
                `historian failure: source=validation reason="${validatedPass.error}" chunkRange=${chunk.startIndex}-${chunk.endIndex} fallbackModel=${deps.fallbackModelId ?? "<none>"} twoPass=${deps.historianTwoPass ? "true" : "false"}`,
            );
            const failCount = incrementHistorianFailure(db, sessionId, validatedPass.error);
            telemetry.failureReason = validatedPass.failureReason ?? validatedPass.error;
            await notifyCountedFailure(
                failCount,
                buildHistorianFailureNotice(failCount, validatedPass.error),
            );
            return;
        }
        retainDrainReservationForRetryThrottle = false;

        const emittedCompartments = validatedPass.compartments;

        // Discard-last boundary healing: the LAST compartment of a greedy-consume
        // run was decided WITHOUT lookahead (historian can't see past the chunk),
        // so its boundary is structurally unreliable — unlike every earlier
        // compartment, which the messages that followed it validated. If historian
        // consumed ~the whole chunk (≤ BOUNDARY_HEALING_SLACK messages of lookahead
        // past the last compartment), drop that provisional last compartment so it
        // is re-derived next run with real following context. The existing
        // `offset = lastCompartment.end + 1` logic then re-reads its range at the
        // head — zero extra plumbing. Guards:
        //   - at least two compartments were emitted, so one remains and publication advances.
        //   - the retained boundary cannot split a completed invocation/result pair.
        //   - not emergency: at ≥95% recovery we need maximum relief NOW, so keep
        //     all k and accept the boundary risk (correctness > quality).
        // Self-healing: a wrong discard re-derives the same compartment next run
        // (now non-last → persisted), so erring toward more slack is safe.
        const inEmergency = getOverflowState(db, sessionId).needsEmergencyRecovery;
        let persistedCompartments = emittedCompartments;
        if (
            !inEmergency &&
            !forceKeepLastCompartmentForChunk &&
            shouldDiscardLastHistorianCompartment(emittedCompartments, chunk)
        ) {
            const lastEmitted = emittedCompartments[emittedCompartments.length - 1];
            const lookaheadMargin = chunk.endIndex - lastEmitted.endMessage;
            persistedCompartments = emittedCompartments.slice(0, -1);
            telemetry.discardedLast = true;
            sessionLog(
                sessionId,
                `historian discard-last: dropped provisional compartment ${lastEmitted.startMessage}-${lastEmitted.endMessage} (lookaheadMargin=${lookaheadMargin} <= ${HISTORIAN_BOUNDARY_HEALING_SLACK}); will re-derive from raw next run`,
            );
        }

        // The historian may end its last compartment on a row the host never
        // serves by id (an OpenCode 2 instruction update). A request can never
        // be trimmed at such a boundary, so end on the nearest served row and
        // leave the unserved rows for the next run.
        const servedBoundary = snapTerminalCompartmentToServedRow(
            persistedCompartments,
            chunk.lines,
        );
        if (servedBoundary.snapped) {
            const before = persistedCompartments[persistedCompartments.length - 1];
            const after = servedBoundary.compartments[servedBoundary.compartments.length - 1];
            sessionLog(
                sessionId,
                `historian boundary moved off a row the host does not serve: ${before?.startMessage}-${before?.endMessage} -> ${after ? `${after.startMessage}-${after.endMessage}` : "(dropped)"}`,
            );
            persistedCompartments = servedBoundary.compartments;
        }

        const newCompartments = persistedCompartments;

        const lastNewEnd = newCompartments[newCompartments.length - 1]?.endMessage ?? 0;
        if (lastNewEnd + 1 <= offset) {
            telemetry.failureReason = `no forward progress beyond raw message ${offset - 1}`;
            sessionLog(
                sessionId,
                `historian failure: source=no-progress reason="historian returned compartments that did not advance past raw message ${offset - 1}" newCompartmentCount=${newCompartments.length} lastNewEnd=${lastNewEnd} priorEnd=${offset - 1}`,
            );
            sessionLog(sessionId, "historian output discarded: reason=no_forward_progress");
            const failCount = incrementHistorianFailure(
                db,
                sessionId,
                `no forward progress beyond raw message ${offset - 1}`,
            );
            try {
                await notifyCountedFailure(
                    failCount,
                    buildHistorianFailureNotice(
                        failCount,
                        `historian made no forward progress beyond raw message ${offset - 1}`,
                    ),
                );
            } finally {
                // OpenCode can append the notice itself as a no-reply user message.
                // Include it in the wait watermark so it cannot trigger another paid retry.
                recordHistorianNoProgress(boundarySnapshot, inEmergency);
            }
            return;
        }

        retainDrainReservationForRetryThrottle = false;

        // Plan v6 §4: when the runner is preserving the injection cache,
        // defer marker movement until a later materializing transform pass.
        // We persist a pending blob INSIDE the same publish transaction so a
        // crash between publish and drain cannot leave the marker out of sync
        // — either both land or neither does. The drain in
        // transform-postprocess-phase consumes the blob via
        // `applyDeferredCompactionMarker`.
        //
        // Direct apply (legacy path) still fires for non-deferring callers
        // (recomp / partial-recomp / explicit flushes), which clear the
        // injection cache eagerly anyway.
        const deferMarkerApplication = deps.preserveInjectionCacheUntilConsumed === true;

        const lastCompartmentEnd = lastNewEnd;
        const lastNewEndMessageId = newCompartments[newCompartments.length - 1]?.endMessageId;

        // The host directory is used for launching children and registration;
        // memory ownership stays with the session decision used to build the prompt.
        const promotionDirectory = sessionDirectory || deps.directory;

        // An unanchored fact could come from the provisional tail, so only facts
        // anchored to earlier kept compartments are safe to promote on a weak tail.
        // Observations and primers still skip the entire weak-tail reply.
        const discardedLast = persistedCompartments.length < emittedCompartments.length;
        const weakLookaheadFinalCompartment = forceKeepLastCompartmentForChunk;
        const skipUnanchoredPromotion = discardedLast || weakLookaheadFinalCompartment;
        const facts = validatedPass.facts;
        const keptFacts: TurnOneFact[] = selectHistorianFactsForPublication(
            facts,
            !skipUnanchoredPromotion
                ? null
                : weakLookaheadFinalCompartment
                  ? Math.min(persistedCompartments.length, emittedCompartments.length - 1)
                  : persistedCompartments.length,
        );

        // Issue #44: gate promotion behind both `memory.enabled` and
        // `memory.auto_promote`. Without this, historian unconditionally
        // wrote project memories (with embeddings) even for users who
        // explicitly disabled the memory feature in config.
        // Two distinct gates:
        //  - embeddingActive: project registration + history (compartment chunk)
        //    embedding fire whenever the session has a project directory. History
        //    embedding is the ctx_search substrate and depends only on the
        //    embedding provider (checked inside the embed call), never on
        //    `memory.enabled` or auto_promote.
        //  - promotionActive: writing facts as project memories requires the
        //    memory feature AND auto_promote (a user who disabled auto-promotion
        //    still wants search/embedding, just not auto-written memories).
        const embeddingActive = !!promotionDirectory && !!projectPath;
        const promotionActive = embeddingActive && memoryEnabled && deps.autoPromote !== false;
        const promotionProjectIdentity = projectPath;

        // discard-last: drop events anchored to the discarded provisional
        // compartment (atCompartment is a 1-based index into the EMITTED list;
        // anything > persistedCompartments.length pointed at the dropped tail).
        // They re-emit next run anchored to the persisted range.
        const publishableEvents = (validatedPass.events ?? []).filter((e) => {
            if (typeof e.atCompartment !== "number") return !weakLookaheadFinalCompartment;
            if (e.atCompartment > persistedCompartments.length) return false;
            if (weakLookaheadFinalCompartment && e.atCompartment >= emittedCompartments.length) {
                return false;
            }
            return true;
        });
        const weakTailReason = telemetry.discardedLast
            ? "discarded_last"
            : discardedLast
              ? "unserved_final_compartment"
              : weakLookaheadFinalCompartment
                ? "weak_lookahead_final_compartment"
                : null;
        let promotedFactRefs: Array<{ memoryId: number; content: string }> = [];
        let promotedFactCount = 0;
        let publishedEventCount = 0;
        let persistedIds: number[] = [];

        // Append new compartments (existing stay untouched in DB) and publish all
        // synchronous durable side effects atomically. BEGIN IMMEDIATE ensures the
        // lease holder check and subsequent writes share one fresh write-locked
        // snapshot across sibling processes.
        const holderId = deps.compartmentLeaseHolderId;
        if (!holderId) {
            sessionLog(sessionId, "historian publish skipped: missing compartment lease holder");
            sessionLog(
                sessionId,
                "historian output discarded: reason=missing_compartment_lease_holder",
            );
            rollbackDrainReservation();
            return;
        }
        const boundaryCheckStarted = startHistorianPublishStage(
            sessionId,
            "dangling-boundary-check",
            `compartments=${newCompartments.length}`,
        );
        const danglingBoundary = findDanglingPublicationBoundary(sessionId, newCompartments);
        if (danglingBoundary) {
            const reason = `compartment boundary disappeared before publication (sequence=${danglingBoundary.sequence} side=${danglingBoundary.side} missing_id=${danglingBoundary.messageId})`;
            telemetry.failureReason = `publish-boundary: ${reason}`;
            finishHistorianPublishStage(
                sessionId,
                "dangling-boundary-check",
                boundaryCheckStarted,
                "discarded",
                `missing_id=${danglingBoundary.messageId}`,
            );
            sessionLog(
                sessionId,
                `historian publish refused: sequence=${danglingBoundary.sequence} side=${danglingBoundary.side} missing_id=${danglingBoundary.messageId}; raw snapshot changed during the historian run`,
            );
            sessionLog(sessionId, "historian output discarded: reason=dangling_boundary");
            const failCount = incrementHistorianFailure(db, sessionId, reason);
            await notifyCountedFailure(failCount, buildHistorianFailureNotice(failCount, reason));
            rollbackDrainReservation();
            return;
        }
        finishHistorianPublishStage(
            sessionId,
            "dangling-boundary-check",
            boundaryCheckStarted,
            "completed",
        );
        const expectedInput: MessageInputDigests = new Map();
        retainHistorianInputDigests(
            expectedInput,
            chunk,
            newCompartments,
            deps.historianExpandTools,
        );
        const inputCheck = createHistorianInputCheck(expectedInput);
        const dropsStarted = startHistorianPublishStage(
            sessionId,
            "post-publish-drops",
            `range=${offset}-${lastCompartmentEnd}`,
        );
        const compartmentTagKeys = await getRawSessionTagKeysThrough(
            sessionId,
            lastCompartmentEnd,
            { db, fromMessageIndex: offset, onMessage: inputCheck.observe },
        );
        if (!inputCheck.matches()) {
            finishHistorianPublishStage(sessionId, "post-publish-drops", dropsStarted, "discarded");
            sessionLog(sessionId, "historian output discarded: reason=input_changed");
            await reportInputMismatch(HISTORIAN_INPUT_CHANGED);
            return;
        }
        const preparedDrops = prepareCompartmentDrops(
            db,
            sessionId,
            lastCompartmentEnd,
            compartmentTagKeys,
            offset,
        );
        let published = false;
        const transactionStartedAt = startHistorianPublishStage(sessionId, "publish-txn");
        const lockAcquiredAt = await beginSqliteWriterAsync(db, "historian-publish");
        try {
            if (!isCompartmentLeaseHeld(db, sessionId, holderId)) {
                db.exec("ROLLBACK");
                rollbackDrainReservation();
                sessionLog(
                    sessionId,
                    "historian publish skipped: compartment lease no longer held",
                );
                sessionLog(sessionId, "historian output discarded: reason=compartment_lease_lost");
                finishHistorianPublishStage(
                    sessionId,
                    "publish-txn",
                    transactionStartedAt,
                    "discarded",
                    "reason=compartment_lease_lost",
                );
                return;
            }
            appendCompartments(db, sessionId, persistedCompartments);
            // v2 (E2): resolve durable ids for the compartments we just appended.
            // They are the last `persistedCompartments.length` rows by sequence
            // (appendCompartments inserts at the tail). Used for events anchoring +
            // embedding. Pure DB read — cheap, no message mutation.
            // Only the rows just appended are read, not the session's whole archive.
            const durableRows = (
                db
                    .prepare(
                        "SELECT id, start_message AS startMessage, end_message AS endMessage FROM compartments WHERE session_id = ? ORDER BY sequence DESC LIMIT ?",
                    )
                    .all(sessionId, persistedCompartments.length) as Array<{
                    id: number;
                    startMessage: number;
                    endMessage: number;
                }>
            ).reverse();
            persistedIds = durableRows.map((c) => c.id);
            // The historian emits only this chunk's facts. This transaction also commits
            // turn one's publication, once: the activity ledger counts the new
            // compartments, and the reply's selected facts (
            // one tied to a discarded or weak final compartment is dropped and comes
            // back when the next run re-derives those lines) go to one of three places.
            // - `enabled` lane: every published fact becomes a candidate with its
            //   resolved anchor; nothing is promoted, a later reconcile step decides.
            // - `dormant` lane, project memory owned by the Rust module: each fact
            //   becomes a candidate with an unknown anchor, since this process may not
            //   write those memories.
            // - `dormant` lane, project memory owned here: facts are promoted to
            //   project memory below, in the same transaction as the protected-tail
            //   publication floor (`recordProtectedTailPublicationFloor`), so a crash
            //   cannot advance past facts that never became memories.
            const memoryAuthorityHere = tsOwnsMemory(db, publicationProjectPath);
            const candidateFacts =
                turnOneLane === "enabled"
                    ? memoryEnabled
                        ? keptFacts
                        : []
                    : promotionActive && !memoryAuthorityHere
                      ? keptFacts
                      : [];
            const turnOnePublication = commitTurnOnePublication(db, {
                send: turnOneSend,
                projectPath: publicationProjectPath,
                sessionId,
                compartments: durableRows.map((row, index) => ({
                    id: row.id,
                    startMessage: row.startMessage,
                    endMessage: row.endMessage,
                    replyStartMessage: persistedCompartments[index]?.startMessage ?? -1,
                    replyEndMessage: persistedCompartments[index]?.endMessage ?? -1,
                })),
                blocks:
                    turnOneLane === "enabled"
                        ? blocksSentToHistorian(chunk.printedBlocks, chunk.text, chunkText)
                        : [],
                candidateFacts,
                honourAnchors: turnOneLane === "enabled",
            });
            recordTurnOneCounter(db, {
                projectPath: publicationProjectPath,
                key: counterKey,
                harness,
                carrier,
                state: "counter_reset",
            });
            if (turnOnePublication.candidatesInserted > 0) {
                sessionLog(
                    sessionId,
                    `historian turn one: recorded ${turnOnePublication.candidatesInserted} candidate fact(s) (${turnOnePublication.anchoredCandidates} anchored, ${turnOnePublication.blocksStored} block(s))${turnOnePublication.authorityElsewhere ? "; memory authority is the module" : ""}`,
                );
            }
            if (
                turnOneLane === "dormant" &&
                memoryAuthorityHere &&
                promotionActive &&
                keptFacts.length > 0
            ) {
                try {
                    const promotion = promoteSessionFactsDurable(
                        db,
                        sessionId,
                        promotionProjectIdentity,
                        keptFacts,
                    );
                    promotedFactRefs = promotion.newMemoryRefs;
                    promotedFactCount = promotion.factsPromoted;
                } catch (error) {
                    if (error instanceof ModuleMemoryAuthorityError) {
                        // A project flipped back to the TS transform can still have
                        // MODULE memory authority (authority does not follow the
                        // transform-mode knob). Fact promotion is a side channel;
                        // failing the whole publish here blocks history compaction
                        // entirely, which starves overflow recovery. Skip the facts,
                        // keep the compartments.
                        promotedFactRefs = [];
                        promotedFactCount = 0;
                        sessionLog(
                            sessionId,
                            "fact promotion skipped: project memory is module-managed; compartments publish without facts",
                        );
                    } else {
                        throw error;
                    }
                }
            }

            // v2 (E2): persist historian-extracted events (stored, NOT rendered).
            // Independent of memory flags — events are a separate corpus for a future
            // dreamer aggregation feature, not project memory. Best-effort and
            // re-derivable, so an event failure logs and does NOT abort facts/boundary.
            if (publishableEvents.length > 0) {
                try {
                    insertCompartmentEvents(db, sessionId, publishableEvents, persistedIds);
                    publishedEventCount = publishableEvents.length;
                    sessionLog(
                        sessionId,
                        `stored ${publishableEvents.length} compartment event(s)`,
                    );
                } catch (error) {
                    sessionLog(sessionId, "failed to store compartment events:", error);
                }
            }

            queuePreparedCompartmentDrops(db, preparedDrops);
            finishHistorianPublishStage(
                sessionId,
                "post-publish-drops",
                dropsStarted,
                "completed",
                `range=${offset}-${lastCompartmentEnd}`,
            );

            clearHistorianFailureState(db, sessionId);
            // Healthy historian progress — clear the drain-failure backoff so the
            // emergency catch-up latch can bypass the budget freely again.
            clearHistorianDrainFailure(db, sessionId);
            // A publication is progress, not proof that the next request fits:
            // after a switch to a much smaller model one summary can leave it
            // several times over the window. The overflow recovery flag stays
            // armed until a recovery pass counts its request under the line
            // (transform.ts) or another disarm proves it stale. This floor also
            // resets the no-eligible-head count, since the run made progress.
            recordProtectedTailPublicationFloor(db, sessionId, lastCompartmentEnd + 1);
            drainReservation = null;
            if (deferMarkerApplication && lastNewEndMessageId) {
                (deps.compactionMarkerStrategy?.setPending ?? setPendingCompactionMarkerState)(
                    db,
                    sessionId,
                    {
                        ordinal: lastCompartmentEnd,
                        endMessageId: lastNewEndMessageId,
                        publishedAt: Date.now(),
                    },
                );
            }
            db.exec("COMMIT");
            published = true;
            publishCommitted = true;
            clearHistorianHistoryWait(sessionId);
            finishHistorianPublishStage(
                sessionId,
                "publish-txn",
                transactionStartedAt,
                "completed",
                `compartments=${persistedCompartments.length}`,
            );
            // Held time only: the publish stage above already includes the wait
            // for the writer lock.
            logSlowWriteTransaction("historian-publish", lockAcquiredAt);
        } catch (error) {
            finishHistorianPublishStage(sessionId, "publish-txn", transactionStartedAt, "failed");
            throw error;
        } finally {
            if (!published) {
                try {
                    db.exec("ROLLBACK");
                } catch {
                    // Transaction may already be closed by an early rollback.
                }
            }
        }
        // Background publication normally preserves the injection cache until
        // a materializing pass can rebuild history and apply queued drops
        // together. Explicit recomp paths leave preserve=false and invalidate
        // immediately.
        if (deps.preserveInjectionCacheUntilConsumed !== true) {
            clearInjectionCache(sessionId);
        }

        // Signal publication immediately after COMMIT. All publish-visible durable
        // state (compartments, boundary floor, promoted facts, event attempts, and
        // drop queue) is already in the transaction above; embedding registration
        // and provider calls below are post-commit best-effort and must never leave
        // a committed publish marked failed or unsignaled.
        deps.onCompartmentStatePublished?.(sessionId);

        // Inject compaction marker into OpenCode's DB.
        // When deferring (plan v6 §4), the pending blob was already written
        // in-transaction and `onDeferredMarkerPending` signals the drain set.
        // When NOT deferring, fall back to the legacy direct-apply path.
        if (deferMarkerApplication) {
            deps.onDeferredMarkerPending?.(sessionId);
        } else {
            try {
                if (
                    !deps.compactionMarkerStrategy?.publish ||
                    deps.compactionMarkerStrategy.publish === updateCompactionMarkerAfterPublication
                )
                    await prepareCompactionMarkerCandidates(sessionId);
                (deps.compactionMarkerStrategy?.publish ?? updateCompactionMarkerAfterPublication)(
                    db,
                    sessionId,
                    lastCompartmentEnd,
                    sessionDirectory,
                );
            } catch (error) {
                // Same outcome as the update reporting false: the compartments stand and
                // the marker catches up on a later publication.
                sessionLog(sessionId, "compaction-marker update after publish failed:", error);
            }
        }

        // v2: the LLM compressor is gone — deterministic decay-tier rendering
        // (decay-render.ts) replaces it. Older compartments demote tiers at
        // render time with no LLM pass.
        updateSessionMeta(db, sessionId, { compartmentInProgress: false });
        completedSuccessfully = true;
        if (weakTailReason) {
            logWeakTailFactPromotion(sessionId, {
                reason: weakTailReason,
                emitted: facts.length,
                stored: promotedFactCount,
            });
        }

        // historian_runs telemetry — full success metrics (recorded in finally).
        {
            const facts = validatedPass.facts ?? [];
            const validIds = persistedIds.filter((id): id is number => typeof id === "number");
            const imp = summarizeImportance(persistedCompartments.map((c) => c.importance ?? 50));
            telemetry.status = "success";
            telemetry.failureReason = null;
            telemetry.unprocessedFrom = lastCompartmentEnd + 1;
            telemetry.compartmentsProduced = persistedCompartments.length;
            telemetry.compartmentIdMin = validIds.length > 0 ? Math.min(...validIds) : null;
            telemetry.compartmentIdMax = validIds.length > 0 ? Math.max(...validIds) : null;
            telemetry.factsEmitted = facts.length;
            telemetry.factsByCategory = facts.length > 0 ? tallyFactsByCategory(facts) : null;
            telemetry.factsPromoted = promotedFactCount;
            telemetry.eventsEmitted = (validatedPass.events ?? []).length;
            telemetry.eventsPublished = publishedEventCount;
            telemetry.importanceMin = imp.min;
            telemetry.importanceMax = imp.max;
            telemetry.importanceAvg = imp.avg;
            // legacy stays false — incremental publish always produces v2 rows.
        }

        onNoteTrigger(db, sessionId, "historian_complete");

        // v2: compute + store raw chunk embeddings (the ctx_search semantic
        // substrate over session history). Fire-and-forget, best-effort, gated by
        // memory flags so a memory-off user never hits the embedding endpoint.
        const embeddingsStarted = startHistorianPublishStage(sessionId, "embeddings");
        if (embeddingActive) {
            const chunksToEmbed = persistedCompartments
                .map((c, i) => ({
                    id: persistedIds[i],
                    startMessage: c.startMessage,
                    endMessage: c.endMessage,
                    sourceChunkText: chunk.text,
                }))
                .filter((c) => typeof c.id === "number");
            void (async () => {
                let failed = false;
                try {
                    await deps.ensureProjectRegistered?.(promotionDirectory, db);
                } catch (error) {
                    failed = true;
                    sessionLog(sessionId, "project registration after publish failed:", error);
                }
                try {
                    await embedPromotedFacts(
                        db,
                        sessionId,
                        promotionProjectIdentity,
                        promotedFactRefs,
                    );
                } catch (error) {
                    failed = true;
                    sessionLog(sessionId, "promoted fact embedding dispatch failed:", error);
                }
                try {
                    await embedAndStoreCompartmentChunks(
                        db,
                        sessionId,
                        promotionProjectIdentity,
                        chunksToEmbed,
                    );
                } catch (error) {
                    failed = true;
                    sessionLog(sessionId, "compartment embedding dispatch failed:", error);
                } finally {
                    finishHistorianPublishStage(
                        sessionId,
                        "embeddings",
                        embeddingsStarted,
                        failed ? "failed" : "completed",
                        `compartments=${chunksToEmbed.length}`,
                    );
                }
            })();
        } else {
            finishHistorianPublishStage(
                sessionId,
                "embeddings",
                embeddingsStarted,
                "completed",
                "skipped=memory_disabled",
            );
        }

        // Store user behavior observations as candidates ONLY when the user-memory
        // feature is enabled. Without this gate we'd persist behavioral candidates
        // for users who opted out of user memories entirely (privacy).
        // Actual final wrapup chunks skip unanchored observations because the kept
        // tail has weak lookahead; token-capped chunks still promote observations
        // so facts from a never-re-read persisted range are not lost.
        if (
            memoryOwnerAvailable &&
            deps.experimentalUserMemories === true &&
            !skipUnanchoredPromotion &&
            validatedPass.userObservations &&
            validatedPass.userObservations.length > 0
        ) {
            try {
                const lastNew = newCompartments[newCompartments.length - 1];
                insertUserMemoryCandidates(
                    db,
                    validatedPass.userObservations.map((obs) => ({
                        content: obs,
                        sessionId,
                        sourceCompartmentStart: newCompartments[0]?.startMessage,
                        sourceCompartmentEnd: lastNew?.endMessage,
                    })),
                );
                sessionLog(
                    sessionId,
                    `stored ${validatedPass.userObservations.length} user memory candidate(s)`,
                );
            } catch (error) {
                sessionLog(sessionId, "failed to store user memory candidates:", error);
            }
        }

        // Primers v1 are recall-only side-table writes (dashboard + ctx_search),
        // never prompt injection. Use the same actual-final weak-lookahead gate as
        // facts and observations.
        if (
            !skipUnanchoredPromotion &&
            promotionProjectIdentity &&
            validatedPass.primerCandidates &&
            validatedPass.primerCandidates.length > 0
        ) {
            try {
                const firstNew = newCompartments[0];
                const lastNew = newCompartments[newCompartments.length - 1];
                // The stable occurrence key intentionally excludes question text;
                // therefore a source chunk stores at most one candidate occurrence
                // (its origin-compartment tag is the single tagged origin).
                const [candidate] = validatedPass.primerCandidates;
                // Origin-tag: narrow the source to the SPECIFIC compartment the
                // question came from (refresh-primers seeds its investigation from
                // that compartment's raw chunk). `originCompartmentIndex` is 1-based
                // into the emitted list — the SAME convention as <events>
                // at_compartment. Fall back to the chunk span when untagged or
                // out of range (loose but non-fatal — never fail the pass).
                const idx = candidate.originCompartmentIndex;
                const origin =
                    typeof idx === "number" && idx >= 1 && idx <= newCompartments.length
                        ? newCompartments[idx - 1]
                        : undefined;
                const startC = origin ?? firstNew;
                const endC = origin ?? lastNew;
                const sourceStartMessageId =
                    startC?.startMessageId || `ordinal:${startC?.startMessage ?? chunk.startIndex}`;
                const sourceEndMessageId =
                    endC?.endMessageId || `ordinal:${endC?.endMessage ?? lastCompartmentEnd}`;
                const times = getMessageTimesFromOpenCodeDb(sessionId, [sourceStartMessageId]);
                const sourceMessageTime = times.get(sourceStartMessageId) ?? Date.now();
                const stored = insertPrimerCandidates(db, [
                    {
                        projectPath: promotionProjectIdentity,
                        harness: deps.hiddenCompletionExecutor?.capabilities.harness ?? "opencode",
                        sessionId,
                        question: candidate.question,
                        sourceCompartmentStart: startC?.startMessage,
                        sourceCompartmentEnd: endC?.endMessage,
                        sourceStartMessageId,
                        sourceEndMessageId,
                        sourceMessageTime,
                    },
                ]);
                sessionLog(
                    sessionId,
                    `stored ${stored.length} primer candidate occurrence(s)${origin ? " (origin-tagged)" : " (chunk-span fallback)"}`,
                );
            } catch (error) {
                sessionLog(sessionId, "failed to store primer candidates:", error);
            }
        }
        sessionLog(
            sessionId,
            `historian publish completed: compartments=${persistedCompartments.length} range=${offset}-${lastCompartmentEnd}`,
        );

        // Turn two: on an enabled lane, reconcile this publication's candidates (and
        // the project's retryable backlog) with existing memory on the same child.
        // It runs as its own task after this run settles (see
        // `scheduleHistorianTurnTwo`), which takes over the child.
        if (
            retainedChild &&
            turnOneProfileAuthorized(
                authorizationRequest,
                validatedPass.reportedProfile,
                selection.validatedProfiles,
                deps.memoryLifecycleTrialAuthorization,
            )
        ) {
            const child = retainedChild;
            retainedChild = undefined;
            scheduleHistorianTurnTwo({
                db,
                sessionId,
                projectPath: publicationProjectPath,
                publicationId: turnOneSend.publicationId,
                child,
                harness: deps.hiddenCompletionExecutor?.capabilities.harness ?? "opencode",
                carrier: deps.hiddenCompletionExecutor ? "hidden-completion" : "opencode-session",
                memoryEnabled,
                autoPromote: deps.autoPromote !== false,
                timeoutMs: historianTimeoutMs ?? DEFAULT_HISTORIAN_TIMEOUT_MS,
                validatedProfiles: selection.validatedProfiles,
                trialAuthorization: deps.memoryLifecycleTrialAuthorization,
                formatInstructions: authorizationRequest.formatInstruction,
                beforeResolve: async () => {
                    if (
                        deps.historianTurnTwo === "off" ||
                        deps.historianTurnTwoIsEnabled?.() === false
                    ) {
                        await sweep();
                        return false;
                    }
                    return true;
                },
                embedQuery: deps.memoryLifecycleEmbedQuery,
            });
        }
    } catch (error: unknown) {
        if (publishCommitted) {
            // The publication is durable and was signaled right after COMMIT. Counting this
            // as a historian failure would warn the user about a run that succeeded and
            // feed the failure backoff.
            telemetry.status = "success";
            telemetry.failureReason = `post_publish_exception: ${externalHistorianFailureReason(error, "exception")}`;
            sessionLog(
                sessionId,
                `historian post-publish step failed; publication stands: ${describeError(error).brief}`,
            );
            return;
        }
        if (worker && !isCurrent()) {
            if (deps.isHistorianInstanceDisposed?.()) recordDisposedRun();
            return;
        }
        if (error instanceof RawOrdinalsNotReady && !historianRunStarted) {
            deferUntilOrdinalsReady("bounded read refused");
            return;
        }
        const desc = describeError(error);
        // Historian runs are fail-closed because they update durable compartment state.
        telemetry.failureReason = externalHistorianFailureReason(error, "exception");
        sessionLog(
            sessionId,
            `historian failure: source=exception ${desc.brief}${desc.stackHead ? ` stackHead="${desc.stackHead}"` : ""}`,
        );
        if (!issueNotified) {
            const failCount = incrementHistorianFailure(db, sessionId, desc.brief);
            await notifyCountedFailure(
                failCount,
                buildHistorianFailureNotice(failCount, desc.brief),
            );
        }
    } finally {
        if (retainedChild) {
            try {
                await retainedChild.close();
            } catch (error) {
                sessionLog(sessionId, "historian child close failed:", error);
            }
        }
        if (!completedSuccessfully) {
            if (!retainDrainReservationForRetryThrottle) {
                rollbackDrainReservation();
            } else {
                // A genuine historian failure (model error / no output / invalid
                // output) — the same condition that retains the drain reservation as
                // a retry throttle. Record it so the emergency catch-up latch's
                // bypass is suppressed for a short backoff and a broken historian
                // can't retry-thrash every pass under the latch.
                recordHistorianDrainFailure(db, sessionId);
            }
            if (!worker || deps.isHistorianInstanceDisposed?.() || isCurrent())
                updateSessionMeta(db, sessionId, { compartmentInProgress: false });
        }
        // Count hidden-run cancellation, but not a discarded historian read.
        if (
            !discardedRead &&
            (!workerSource?.historian || deps.isHistorianInstanceDisposed?.() || isCurrent())
        )
            recordTelemetry();
    }
}
