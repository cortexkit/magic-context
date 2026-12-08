import { getLastCompartmentEndMessage } from "../../features/magic-context/compartment-storage";
import { sessionDecisionCalibration } from "../../features/magic-context/session-decision-calibration";
import {
    loadProtectedTailMeta,
    markProtectedTailPolicyV3Seeded,
    type ProtectedTailMeta,
    recordProtectedTailNoEligibleHead,
    resetProtectedTailNoEligibleHead,
} from "../../features/magic-context/storage-meta-persisted";
import { getAllStatusTagTokenTotalsFlat } from "../../features/magic-context/storage-tags";
import { escalationBands } from "../../shared/escalation-bands";
import { log, sessionLog } from "../../shared/logger";
import type { Database } from "../../shared/sqlite";
import { deriveTriggerBudget } from "./derive-budgets";
import { omitIncompleteFileTokenTotals } from "./file-token-coverage";
import { retreatPastHostUnservedRows } from "./host-served-rows";
import {
    getCachedAbsoluteMessageCount,
    getLegacyProtectedTailStartOrdinal,
    getRawSessionMessageOrdinalCount,
    readRawSessionMessageIdOrdinalsForRange,
    readRawSessionMessageRange,
    readRawSessionMessages,
} from "./read-session-chunk";
import { hasMeaningfulUserText } from "./read-session-formatting";
import type { RawMessage } from "./read-session-raw";
import {
    buildToolArcs,
    buildTrueRawTokenIndex,
    completedToolArcCrossesBoundary,
    computeRawRangeFingerprint,
    fenceBoundaryForCompletedToolArcs,
    fenceBoundaryForToolArcs,
    type TrueRawTokenIndex,
} from "./read-session-true-raw-tokens";

export type BoundaryMode =
    | "trigger"
    | "incremental-runner"
    | "transform-force"
    | "manual-full-recomp"
    | "manual-partial-recomp"
    | "manual-wrapup"
    | "pi-trigger"
    | "pi-runner";

export interface BoundaryUsage {
    percentage: number;
    inputTokens: number;
}

export interface ResolvedBoundaryContext {
    sessionId: string;
    mode: BoundaryMode;
    contextLimit: number;
    executeThresholdPercentage: number;
    triggerBudget: number;
    protectedTailTokens?: number;
    usage: BoundaryUsage | null;
    usageSource: "live" | "persisted" | "provisional-zero" | "manual-none";
    lastCompartmentEndOrdinal: number;
    lastCompartmentEndMessageId?: string | null;
    priorBoundaryOrdinal: number;
    protectedTailPolicyVersion: number;
    migrationFloorActive: boolean;
    emergencyTailScale?: 0.5 | 0.25;
    /** Recovery from overflow or a switch to a smaller context window must drain even a small head. */
    recovery?: boolean;
    /** One admitted trigger evaluation may cross the live prompt without changing any other fence. */
    liftLivePromptFloor?: boolean;
    providerShapeVersion: "opencode-v1" | "pi-folded-v1";
    cacheNamespace: string;
    createdAt?: number;
    /**
     * Durable per-message token totals (sum of the message's all-status tag
     * token_counts), keyed by real message id. When present, the boundary's
     * token index reads these instead of re-tokenizing the raw session — the
     * restart-durable fast path. A message missing here (or with a NULL-count
     * tag) falls back to live tokenization. Explicit maps support callers with
     * their own token source; store-backed callers load only the requested owners.
     */
    storedTokenTotals?: Map<string, number>;
    /** Separate all-status text/input weights; never substitute full-size totals for these. */
    storedSummaryRemovedTokenTotals?: Map<string, number>;
    storedTokenTotalsForMessages?: (
        messageIds: string[],
        messages?: readonly RawMessage[],
    ) =>
        | {
              totals: Map<string, number>;
              summaryRemovedTotals: Map<string, number>;
          }
        | undefined;
    calibration?: ReturnType<typeof sessionDecisionCalibration>;
}

export interface ProtectedTailBoundarySnapshot {
    sessionId: string;
    mode: BoundaryMode;
    offset: number;
    /** Latest compartment anchor observed with offset; present on production resolutions. */
    lastCompartmentEndMessageId?: string | null;
    offsetMessageId: string | null;
    protectedTailStart: number;
    protectedTailStartMessageId: string | null;
    eligibleEndOrdinal: number;
    eligibleEndMessageId: string | null;
    rawMessageCountAtTrigger: number;
    rawLastMessageIdAtTrigger: string | null;
    N: number;
    usagePercentage: number;
    usageInputTokens: number;
    usageSource: ResolvedBoundaryContext["usageSource"];
    contextLimit: number;
    executeThresholdPercentage: number;
    triggerBudget: number;
    protectedTailTokens?: number;
    priorBoundaryOrdinal: number;
    migrationFloorActive: boolean;
    emergencyTailScale?: 0.5 | 0.25;
    /** Carries recovery admission through historian snapshot refreshes. */
    recovery?: boolean;
    /**
     * True when the trigger resolved this boundary with the one-pass live-prompt
     * floor lift. A historian run that re-resolves a stale copy of this snapshot
     * must lift the floor again, or a session with a single prompt has no head
     * to summarize below the force band. Only the run started from this
     * snapshot may use it; nothing else should copy it.
     */
    liftLivePromptFloor?: boolean;
    providerShapeVersion: "opencode-v1" | "pi-folded-v1";
    cacheNamespace: string;
    createdAt: number;
    rawRangeFingerprint: string;
    trueRawEligibleTokens: number;
    /** Text and tool inputs reserved against the run's drain budget, regardless of drop state. */
    summaryRemovedEligibleTokens: number;
    oversizeAtomicUnit: boolean;
    boundaryReason: string;
    /** Captured before drain reservation; historian runners log these diagnostics without rereading newer history. */
    diagnostics?: BoundaryDiagnostics;
}

export interface BoundaryDiagnostics {
    tailTarget: ProtectedTailTokenTarget;
    usable: number;
    usagePercentage: number;
    N: number;
    triggerBudget: number;
    capTokens: number;
    capTier: "normal" | "80" | "95";
    drainBudget: "not-reserved; does-not-size-cap";
    sizeWalkStart: number;
    protectedTailStart: number;
    livePromptFloor: {
        ordinal: number | null;
        messageId?: string | null;
        from: number;
        to: number;
    };
    head: HeadCapDiagnostics;
}

export interface HeadCapDiagnostics {
    offset: number;
    capEnd: number;
    capTokenSum: number;
    completedFence: {
        from: number;
        to: number;
        arcs: Array<{ assistant: number; result: number }>;
        tokenMass: number;
    };
    oversizeAdmission: { from: number; to: number };
    openArcClamp: { from: number; to: number };
    completedRefence: HeadCapDiagnostics["completedFence"];
    eligibleEnd: number;
}

export function describeBoundaryDiagnostics(snapshot: ProtectedTailBoundarySnapshot): string {
    return `boundaryDiagnostics=${JSON.stringify(snapshot.diagnostics ?? { unavailable: true, boundaryReason: snapshot.boundaryReason })}`;
}

function boundaryDiagnostics(
    args: Omit<BoundaryDiagnostics, "capTier" | "drainBudget">,
): BoundaryDiagnostics {
    return {
        ...args,
        capTier: args.usagePercentage >= 95 ? "95" : args.usagePercentage >= 80 ? "80" : "normal",
        drainBudget: "not-reserved; does-not-size-cap",
    };
}

export interface ProtectedTailTokenTarget {
    usable: number;
    rawN: number;
    floorN: number;
    ceilingN: number;
    effectiveFloor: number;
    N: number;
    headroom: number;
    triggerBudget: number;
    reserve: number;
    clamped?: boolean;
    requestedFloor?: number;
}

export interface RawHistoryEligibility {
    lastCompartmentEnd: number;
    offset: number;
    rawMessageCount: number;
    hasRawBeyondLastCompartment: boolean;
}

export interface ProactiveTriggerInfo {
    boundary: ProtectedTailBoundarySnapshot;
    hasProtectedEligibleHead: boolean;
    trueRawEligibleTokens: number;
    tcTokenEstimate: number;
    messageCount: number;
    commitClusterCount: number;
    isMeaningful: boolean;
}

export interface BoundarySnapshotValidationResult {
    ok: boolean;
    reason?: "stale_snapshot" | "model_or_limit_changed";
    detail?: string;
}

export interface WrapupBoundaryPlan {
    snapshot: ProtectedTailBoundarySnapshot;
    /** Raw messages (any role) after the last durable compartment, counted at command start. */
    rawMessagesAboveLastCompartment: number;
    /** Raw-message count used to anchor the keep watermark for the whole wrapup loop. */
    anchorRawMessageCount: number;
    /** First raw ordinal that remains protected by the keep watermark. */
    targetProtectedTailStart: number;
    /** Exclusive eligible end before per-run capping. */
    targetEligibleEndOrdinal: number;
}

const ALPHA = 0.3;
const FLOOR_RATIO = 0.08;
const FLOOR_MIN = 2_000;
const FLOOR_MAX = 12_000;
const ABS_CAP = 96_000;
const MAX_USABLE_RATIO = 0.4;
const RESERVED_HEADROOM_MIN = 1_000;
const RESERVED_HEADROOM_RATIO = 0.02;
const NON_EMERGENCY_MAX_CAP = 250_000;
const FORCE80_MAX_CAP = 500_000;
const FORCE95_MAX_CAP = 750_000;
const NORMAL_HYSTERESIS_TOKENS = 256;

export const RECOVERY_NO_HEAD_LIMIT = 2;

const protectedTailClampWarnSeen = new Set<string>();

function clampPercentage(value: number): number {
    if (!Number.isFinite(value)) return 0;
    return Math.max(0, Math.min(100, value));
}

function clampOrdinal(value: number, rawMessageCount: number): number {
    return Math.max(1, Math.min(rawMessageCount + 1, Math.floor(value)));
}

export function deriveProtectedTailTokenTarget(args: {
    contextLimit: number;
    executeThresholdPercentage: number;
    usagePercentage: number;
    triggerBudget?: number;
    protectedTailTokens?: number;
    sessionId?: string;
}): ProtectedTailTokenTarget {
    const safeContextLimit =
        Number.isFinite(args.contextLimit) && args.contextLimit > 0 ? args.contextLimit : 128_000;
    const safeThreshold = Number.isFinite(args.executeThresholdPercentage)
        ? Math.max(0, args.executeThresholdPercentage)
        : 65;
    const usable = Math.max(1, Math.round((safeContextLimit * safeThreshold) / 100));
    const usage = clampPercentage(args.usagePercentage);
    const triggerBudget =
        args.triggerBudget ?? deriveTriggerBudget(safeContextLimit, safeThreshold);
    const reserve = Math.max(RESERVED_HEADROOM_MIN, Math.round(usable * RESERVED_HEADROOM_RATIO));
    const rawN = Math.round(usable * ALPHA * (1 - usage / 100));
    const headroom = Math.min(triggerBudget + reserve, Math.floor(usable * 0.5));
    const maxUsableCeiling = Math.max(1, usable - headroom);

    if (
        typeof args.protectedTailTokens === "number" &&
        Number.isFinite(args.protectedTailTokens) &&
        args.protectedTailTokens > 0
    ) {
        const configuredTail = Math.floor(args.protectedTailTokens);
        const ceilingN = maxUsableCeiling;
        const floorN = configuredTail;
        const effectiveFloor = Math.min(floorN, ceilingN);
        const N = Math.min(ceilingN, Math.max(effectiveFloor, rawN));
        const clamped = configuredTail > ceilingN;
        if (clamped) {
            const dedupeKey = `${args.sessionId ?? "__global__"}|${configuredTail}|${ceilingN}`;
            if (!protectedTailClampWarnSeen.has(dedupeKey)) {
                protectedTailClampWarnSeen.add(dedupeKey);
                const msg = `protected_tail_tokens clamped: ${configuredTail} → ${ceilingN} (usable=${usable}, headroom=${headroom}); requested floor exceeds usable window`;
                if (args.sessionId) {
                    sessionLog(args.sessionId, `WARN: ${msg}`);
                } else {
                    log(`[magic-context] WARN: ${msg}`);
                }
            }
        }
        return {
            usable,
            rawN,
            floorN,
            ceilingN,
            effectiveFloor,
            N,
            headroom,
            triggerBudget,
            reserve,
            ...(clamped ? { clamped: true, requestedFloor: configuredTail } : {}),
        };
    }

    const floorN = Math.min(FLOOR_MAX, Math.max(FLOOR_MIN, Math.round(usable * FLOOR_RATIO)));
    const ceilingN = Math.max(
        1,
        Math.min(ABS_CAP, Math.floor(usable * MAX_USABLE_RATIO), usable - headroom),
    );
    const effectiveFloor = Math.min(floorN, ceilingN);
    const N = Math.min(ceilingN, Math.max(effectiveFloor, rawN));
    return { usable, rawN, floorN, ceilingN, effectiveFloor, N, headroom, triggerBudget, reserve };
}

export function nonEmergencyPerRunCap(usable: number, N: number): number {
    return Math.min(
        NON_EMERGENCY_MAX_CAP,
        Math.max(2 * N, Math.min(Math.round(0.25 * usable), 100_000)),
    );
}

export function force80PerRunCap(usable: number, N: number): number {
    return Math.min(FORCE80_MAX_CAP, Math.max(3 * N, Math.min(Math.round(0.35 * usable), 150_000)));
}

export function force95PerRunCap(usable: number, N: number): number {
    return Math.min(FORCE95_MAX_CAP, Math.max(4 * N, Math.min(Math.round(0.5 * usable), 250_000)));
}

export function selectPerRunCap(
    snapshot: Pick<
        ProtectedTailBoundarySnapshot,
        "usagePercentage" | "N" | "contextLimit" | "executeThresholdPercentage"
    >,
): number {
    const usable = Math.max(
        1,
        Math.round((snapshot.contextLimit * snapshot.executeThresholdPercentage) / 100),
    );
    if (snapshot.usagePercentage >= 95) return force95PerRunCap(usable, snapshot.N);
    // Capacity sizing deliberately retains its historical 80% tier. For execute
    // thresholds from 84% through 90%, this cap no longer coincides with the
    // derived force-band transition.
    if (snapshot.usagePercentage >= 80) return force80PerRunCap(usable, snapshot.N);
    return nonEmergencyPerRunCap(usable, snapshot.N);
}

function boundaryMessageId(index: TrueRawTokenIndex, ordinal: number): string | null {
    if (ordinal < 1 || ordinal > index.rawMessageCount) return null;
    return index.messageIdAtOrdinal(ordinal);
}

function isSemanticBoundaryCandidate(messageParts: unknown[], role: string): boolean {
    if (role === "user" && hasMeaningfulUserText(messageParts)) return true;
    if (
        messageParts.some(
            (part) =>
                String(
                    typeof part === "object" && part !== null && "type" in part
                        ? (part as { type?: unknown }).type
                        : "",
                ) === "tool",
        )
    ) {
        return true;
    }
    return false;
}

function semanticSnapBoundary(args: {
    messages: ReturnType<typeof readRawSessionMessages>;
    index: TrueRawTokenIndex;
    candidate: number;
    scaledN: number;
    lastCompartmentEndOrdinal: number;
}): number {
    const { messages, index, candidate, scaledN, lastCompartmentEndOrdinal } = args;
    let snapped = candidate;
    for (const message of messages) {
        if (message.ordinal > candidate) break;
        if (message.ordinal < lastCompartmentEndOrdinal + 1) continue;
        if (!isSemanticBoundaryCandidate(message.parts, message.role)) continue;
        snapped = message.ordinal;
    }
    if (snapped === candidate) return candidate;
    const extraTokens =
        index.suffixTokensFromOrdinal(snapped) - index.suffixTokensFromOrdinal(candidate);
    if (extraTokens > Math.min(Math.round(1.5 * scaledN), 48_000)) return candidate;
    const snappedMessage = messages.find((message) => message.ordinal === snapped);
    if (
        snappedMessage?.role === "user" &&
        index.tokenForOrdinal(snapped) > Math.max(2 * scaledN, 64_000)
    ) {
        return candidate;
    }
    return snapped;
}

function snapWrapupBoundaryToUser(args: {
    messages: ReturnType<typeof readRawSessionMessages>;
    index: TrueRawTokenIndex;
    candidate: number;
    offset: number;
    triggerBudget: number;
}): number {
    const { messages, index, candidate, offset, triggerBudget } = args;
    if (candidate <= offset) return candidate;
    const snapTokenLimit = Math.min(Math.max(triggerBudget, 2_000), 48_000);
    for (let ordinal = candidate; ordinal >= offset; ordinal -= 1) {
        const message = messages.find((m) => m.ordinal === ordinal);
        if (!message) continue;
        if (message.role !== "user" || !hasMeaningfulUserText(message.parts)) continue;
        const extraTokens = index.rangeTokens(ordinal, candidate);
        if (extraTokens <= snapTokenLimit) return ordinal;
        return candidate;
    }
    return candidate;
}

function fenceWrapupBoundaryForToolArcs(args: {
    candidate: number;
    arcs: ReturnType<typeof buildToolArcs>;
    lastCompartmentEndOrdinal: number;
}): number {
    let boundary = args.candidate;
    const maxPasses = args.arcs.length + 1;
    for (let pass = 0; pass < maxPasses; pass += 1) {
        let next = boundary;
        for (const arc of args.arcs) {
            if (arc.resOrdinal === null) {
                // An open invocation at or after the watermark is already in the kept
                // tail. An older open invocation is treated as stale/interrupted, which
                // matches the normal boundary resolver's staleness rule.
                continue;
            }
            if (
                arc.invOrdinal >= args.lastCompartmentEndOrdinal + 1 &&
                completedToolArcCrossesBoundary(arc.invOrdinal, arc.resOrdinal, next)
            ) {
                next = arc.invOrdinal;
            }
        }
        if (next === boundary) return boundary;
        boundary = next;
    }
    return boundary;
}

export function applyHeadCap(args: {
    index: TrueRawTokenIndex;
    protectedTailStart: number;
    offset: number;
    arcs: ReturnType<typeof buildToolArcs>;
    lastCompartmentEndOrdinal: number;
    capTokens: number;
    recentOpenArcCutoff: number;
    observeDiagnostics?: (diagnostics: HeadCapDiagnostics) => void;
}): { eligibleEndOrdinal: number; oversizeAtomicUnit: boolean } {
    const {
        index,
        protectedTailStart,
        offset,
        arcs,
        lastCompartmentEndOrdinal,
        capTokens,
        recentOpenArcCutoff,
    } = args;
    const diagnostics: HeadCapDiagnostics = {
        offset,
        capEnd: offset,
        capTokenSum: 0,
        completedFence: { from: offset, to: offset, arcs: [], tokenMass: 0 },
        oversizeAdmission: { from: offset, to: offset },
        openArcClamp: { from: offset, to: offset },
        completedRefence: { from: offset, to: offset, arcs: [], tokenMass: 0 },
        eligibleEnd: offset,
    };
    if (offset >= protectedTailStart) {
        args.observeDiagnostics?.(diagnostics);
        return { eligibleEndOrdinal: offset, oversizeAtomicUnit: false };
    }
    let end = index.findHeadEndForCap(offset, protectedTailStart, capTokens);
    diagnostics.capEnd = end;
    diagnostics.capTokenSum = index.rangeTokens(offset, end);
    let oversizeAtomicUnit = end === offset + 1 && index.tokenForOrdinal(offset) > capTokens;
    let completedFence = fenceBoundaryForCompletedToolArcs(
        end,
        arcs,
        lastCompartmentEndOrdinal + 1,
        (component) => {
            // Capture the actual fence component, not a reconstruction from a later session read.
            diagnostics.completedFence.arcs = component.map((arc) => ({
                assistant: arc.invocation,
                result: arc.result,
            }));
            diagnostics.completedFence.tokenMass = index.rangeTokens(
                Math.min(...component.map((arc) => arc.invocation)),
                Math.max(...component.map((arc) => arc.result)) + 1,
            );
        },
    );
    diagnostics.completedFence.from = end;
    diagnostics.completedFence.to = completedFence;
    diagnostics.oversizeAdmission.from = completedFence;
    // If the cap cuts the leading completed tool-arc component, admit the entire
    // overlapping component rather than returning an empty head. Never cross the
    // protected tail; the open-arc clamp and final completed-arc fence below still apply.
    if (completedFence <= offset && end > offset) {
        const afterFirstArc = fenceBoundaryForCompletedToolArcs(end, arcs, offset + 1);
        if (afterFirstArc <= protectedTailStart) completedFence = afterFirstArc;
    }
    diagnostics.oversizeAdmission.to = completedFence;
    if (completedFence > end) {
        end = Math.min(protectedTailStart, completedFence);
        if (index.rangeTokens(offset, end) > capTokens) oversizeAtomicUnit = true;
    } else {
        end = completedFence;
    }
    diagnostics.openArcClamp.from = end;
    for (const arc of arcs) {
        const resOrdinal = arc.resOrdinal;
        if (resOrdinal === null) {
            // Mirror the boundary fence: only a RECENT open arc (the in-flight
            // call) caps the head. A stale open arc in the eligible head is an
            // interrupted invocation and must not shrink the head to its
            // ordinal (which, for a dead arc at the head edge, would collapse
            // the eligible region and starve the historian).
            if (
                arc.invOrdinal >= recentOpenArcCutoff &&
                arc.invOrdinal >= offset &&
                arc.invOrdinal < end
            ) {
                end = Math.min(end, arc.invOrdinal);
            }
        }
    }
    // An open invocation can sit inside an admitted overlapping component; the
    // clamp above must not leave the final head boundary through a completed arc.
    diagnostics.openArcClamp.to = end;
    diagnostics.completedRefence.from = end;
    end = fenceBoundaryForCompletedToolArcs(
        end,
        arcs,
        lastCompartmentEndOrdinal + 1,
        (component) => {
            diagnostics.completedRefence.arcs = component.map((arc) => ({
                assistant: arc.invocation,
                result: arc.result,
            }));
            diagnostics.completedRefence.tokenMass = index.rangeTokens(
                Math.min(...component.map((arc) => arc.invocation)),
                Math.max(...component.map((arc) => arc.result)) + 1,
            );
        },
    );
    diagnostics.completedRefence.to = end;
    // A component beginning before offset may fence forward past the protected
    // tail. Clamping it back would split the same arc again. There is no valid
    // head in that interval, so wait for a later pass instead.
    if (end > protectedTailStart) end = offset;
    diagnostics.eligibleEnd = end <= offset ? offset : end;
    args.observeDiagnostics?.(diagnostics);
    if (end <= offset && offset < protectedTailStart) {
        return { eligibleEndOrdinal: offset, oversizeAtomicUnit };
    }
    return { eligibleEndOrdinal: end, oversizeAtomicUnit };
}

export function resolveProtectedTailBoundary(
    ctx: ResolvedBoundaryContext,
): ProtectedTailBoundarySnapshot {
    const createdAt = ctx.createdAt ?? Date.now();
    const offset = Math.max(1, ctx.lastCompartmentEndOrdinal + 1);
    const absoluteMessageCount =
        getCachedAbsoluteMessageCount(ctx.sessionId) ??
        getRawSessionMessageOrdinalCount(ctx.sessionId);
    const messages = readRawSessionMessageRange(
        ctx.sessionId,
        Math.max(1, offset - 1),
        absoluteMessageCount,
    );
    const storedWeights = ctx.storedTokenTotalsForMessages?.(
        messages.map((m) => m.id),
        messages,
    );
    const storedTotals = storedWeights?.totals ?? ctx.storedTokenTotals;
    const storedRemovedTotals =
        storedWeights?.summaryRemovedTotals ?? ctx.storedSummaryRemovedTokenTotals;
    const index = buildTrueRawTokenIndex(ctx.sessionId, messages, {
        providerShapeVersion: ctx.providerShapeVersion,
        cacheNamespace: ctx.cacheNamespace,
        calibration: ctx.calibration,
        absoluteMessageCount,
        storedTotalForMessage: storedTotals
            ? (m) => {
                  const v = storedTotals.get(m.id);
                  return v === undefined ? null : v;
              }
            : undefined,
    });
    const summaryRemovedIndex = buildTrueRawTokenIndex(ctx.sessionId, messages, {
        providerShapeVersion: ctx.providerShapeVersion,
        cacheNamespace: ctx.cacheNamespace,
        calibration: ctx.calibration,
        absoluteMessageCount,
        measure: "summary-removed",
        storedTotalForMessage: storedRemovedTotals
            ? (m) => storedRemovedTotals.get(m.id) ?? null
            : undefined,
    });
    const rawMessageCount = index.rawMessageCount;
    const usagePercentage = clampPercentage(ctx.usage?.percentage ?? 0);
    const usageInputTokens = Math.max(0, Math.round(ctx.usage?.inputTokens ?? 0));

    if (rawMessageCount === 0) {
        return {
            sessionId: ctx.sessionId,
            mode: ctx.mode,
            offset,
            lastCompartmentEndMessageId: ctx.lastCompartmentEndMessageId,
            offsetMessageId: null,
            protectedTailStart: 1,
            protectedTailStartMessageId: null,
            eligibleEndOrdinal: 1,
            eligibleEndMessageId: null,
            rawMessageCountAtTrigger: 0,
            rawLastMessageIdAtTrigger: null,
            N: 0,
            usagePercentage,
            usageInputTokens,
            usageSource: ctx.usageSource,
            contextLimit: ctx.contextLimit,
            executeThresholdPercentage: ctx.executeThresholdPercentage,
            triggerBudget: ctx.triggerBudget,
            priorBoundaryOrdinal: ctx.priorBoundaryOrdinal,
            migrationFloorActive: ctx.migrationFloorActive,
            emergencyTailScale: ctx.emergencyTailScale,
            recovery: ctx.recovery,
            providerShapeVersion: ctx.providerShapeVersion,
            cacheNamespace: ctx.cacheNamespace,
            createdAt,
            rawRangeFingerprint: "",
            trueRawEligibleTokens: 0,
            summaryRemovedEligibleTokens: 0,
            oversizeAtomicUnit: false,
            boundaryReason: "empty-session",
        };
    }

    if (ctx.mode === "manual-full-recomp") {
        const arcs = buildToolArcs(messages);
        // Staleness gate (mirrors the trigger path): only the current in-flight
        // call — an open arc within the live recent window — may hold back a full
        // recomp. A stale/interrupted open arc (its result will never arrive)
        // must NOT block /ctx-recomp; otherwise the same dead invocation that
        // froze the historian also freezes the user's manual escape hatch.
        const recompTarget = deriveProtectedTailTokenTarget({
            contextLimit: ctx.contextLimit,
            executeThresholdPercentage: ctx.executeThresholdPercentage,
            usagePercentage: 0,
            triggerBudget: ctx.triggerBudget,
            protectedTailTokens: ctx.protectedTailTokens,
            sessionId: ctx.sessionId,
        });
        const recentOpenArcCutoff = index.findSuffixStartForTokens(recompTarget.N);
        const firstOpenArc = arcs.find(
            (arc) =>
                arc.resOrdinal === null &&
                arc.invOrdinal >= offset &&
                arc.invOrdinal >= recentOpenArcCutoff,
        );
        const protectedTailStart = firstOpenArc?.invOrdinal ?? rawMessageCount + 1;
        const rawRangeFingerprint = computeRawRangeFingerprint(
            messages,
            offset,
            protectedTailStart,
        );
        return {
            sessionId: ctx.sessionId,
            mode: ctx.mode,
            offset,
            lastCompartmentEndMessageId: ctx.lastCompartmentEndMessageId,
            offsetMessageId: boundaryMessageId(index, offset),
            protectedTailStart,
            protectedTailStartMessageId: null,
            eligibleEndOrdinal: protectedTailStart,
            eligibleEndMessageId: boundaryMessageId(index, protectedTailStart - 1),
            rawMessageCountAtTrigger: rawMessageCount,
            rawLastMessageIdAtTrigger: boundaryMessageId(index, rawMessageCount),
            N: 0,
            usagePercentage: 0,
            usageInputTokens: 0,
            usageSource: "manual-none",
            contextLimit: ctx.contextLimit,
            executeThresholdPercentage: ctx.executeThresholdPercentage,
            triggerBudget: ctx.triggerBudget,
            priorBoundaryOrdinal: ctx.priorBoundaryOrdinal,
            migrationFloorActive: false,
            emergencyTailScale: ctx.emergencyTailScale,
            recovery: ctx.recovery,
            providerShapeVersion: ctx.providerShapeVersion,
            cacheNamespace: ctx.cacheNamespace,
            createdAt,
            rawRangeFingerprint,
            trueRawEligibleTokens: index.rangeTokens(offset, protectedTailStart),
            summaryRemovedEligibleTokens: summaryRemovedIndex.rangeTokens(
                offset,
                protectedTailStart,
            ),
            oversizeAtomicUnit: false,
            boundaryReason: firstOpenArc ? "open-tool-arc" : "manual-full-recomp",
        };
    }

    const target = deriveProtectedTailTokenTarget({
        contextLimit: ctx.contextLimit,
        executeThresholdPercentage: ctx.executeThresholdPercentage,
        usagePercentage,
        triggerBudget: ctx.triggerBudget,
        protectedTailTokens: ctx.protectedTailTokens,
        sessionId: ctx.sessionId,
    });
    const scaledN = ctx.emergencyTailScale
        ? Math.max(1, Math.floor(target.N * ctx.emergencyTailScale))
        : target.N;
    const arcs = buildToolArcs(messages);
    let boundary = index.findSuffixStartForTokens(scaledN);
    // The size-walk start (last scaledN tokens) is the live protected-tail
    // window. Open tool arcs at/after it may be the current in-flight call and
    // are protected; open arcs before it are stale (interrupted) and must not
    // fence the boundary. This auto-scales with context (scaledN scales with the
    // window), so a single dead invocation at the eligible-head edge can no
    // longer collapse the boundary to offset and freeze the historian.
    const recentOpenArcCutoff = boundary;
    let boundaryReason = boundary === 1 ? "whole-session-smaller-than-tail" : "size-walk";
    const tokenAtBoundary = index.tokenForOrdinal(boundary);
    if (
        boundary <= rawMessageCount &&
        tokenAtBoundary > Math.max(2 * scaledN, 64_000) &&
        boundary < rawMessageCount
    ) {
        boundary += 1;
        boundaryReason = "huge-message-exception";
    }
    boundary = fenceBoundaryForToolArcs(
        boundary,
        arcs,
        ctx.lastCompartmentEndOrdinal,
        recentOpenArcCutoff,
    );
    const snapped = semanticSnapBoundary({
        messages,
        index,
        candidate: boundary,
        scaledN,
        lastCompartmentEndOrdinal: ctx.lastCompartmentEndOrdinal,
    });
    if (snapped !== boundary) boundaryReason = "semantic-snap";
    boundary = fenceBoundaryForToolArcs(
        snapped,
        arcs,
        ctx.lastCompartmentEndOrdinal,
        recentOpenArcCutoff,
    );
    let runtimeFloor = offset;
    if (ctx.migrationFloorActive) runtimeFloor = Math.max(runtimeFloor, ctx.priorBoundaryOrdinal);
    let protectedTailStart = Math.max(boundary, runtimeFloor);
    // Live-prompt floor: on routine passes without a one-shot escape the boundary must
    // never cross the newest MEANINGFUL user message — compacting the prompt
    // the agent is actively answering replaces it with a narration mid-turn
    // and renders the compaction divider at the live tail (observed in
    // production on a tool-heavy session: the in-flight turn's suffix was all
    // assistant/tool messages, so pure token sizing left the current prompt
    // eligible — structurally impossible under v2's user-turn rule, regained
    // here). Emergency-scaled re-resolution (force-band/95 second attempt) may
    // deliberately cross it: a sparse session with one user turn and a huge
    // assistant tail must stay compactable under genuine pressure (#132),
    // and overflow is strictly worse than narrating the live prompt.
    // The floor lifts at the derived force pressure for the same reason — the
    // sparse #132 session (one user turn, huge assistant tail) must expose a
    // runnable head on the force path's FIRST attempt, not only after the
    // emergency-scaled retry.
    const forceMaterializationPercentage = escalationBands(
        ctx.executeThresholdPercentage,
    ).forceMaterializationPercentage;
    const livePromptFloor: BoundaryDiagnostics["livePromptFloor"] = {
        ordinal: null,
        from: protectedTailStart,
        to: protectedTailStart,
    };
    if (!ctx.emergencyTailScale && usagePercentage < forceMaterializationPercentage) {
        let lastMeaningfulUserOrdinal = 0;
        for (let i = messages.length - 1; i >= 0; i--) {
            const message = messages[i];
            if (message.role !== "user") continue;
            if (!hasMeaningfulUserText(message.parts)) continue;
            lastMeaningfulUserOrdinal = message.ordinal;
            break;
        }
        livePromptFloor.ordinal = lastMeaningfulUserOrdinal || null;
        livePromptFloor.messageId = boundaryMessageId(index, lastMeaningfulUserOrdinal);
        if (!ctx.liftLivePromptFloor && lastMeaningfulUserOrdinal >= offset) {
            protectedTailStart = Math.min(protectedTailStart, lastMeaningfulUserOrdinal);
        }
    }
    livePromptFloor.to = protectedTailStart;
    // Keep defer-pass cache keys stable when a tiny token fluctuation would move the ideal by one message.
    if (
        protectedTailStart > offset &&
        index.rangeTokens(offset, protectedTailStart) <= NORMAL_HYSTERESIS_TOKENS
    ) {
        protectedTailStart = offset;
    }
    protectedTailStart = clampOrdinal(protectedTailStart, rawMessageCount);
    // A user-turn snap lands the eligible end on whatever row precedes the user
    // message. On OpenCode 2 that is often an instruction-update row, which the
    // host never serves by id; keep such rows in the protected tail.
    protectedTailStart = retreatPastHostUnservedRows(messages, protectedTailStart, offset);
    // The live-user floor and host-row retreat run after the initial tool fence.
    // Either can land inside a parallel tool batch. Re-fence toward older history
    // so neither the live prompt nor any result is pulled into the eligible head.
    protectedTailStart = Math.max(
        offset,
        fenceBoundaryForCompletedToolArcs(protectedTailStart, arcs, 1),
    );
    const perRunCap = selectPerRunCap({
        usagePercentage,
        N: scaledN,
        contextLimit: ctx.contextLimit,
        executeThresholdPercentage: ctx.executeThresholdPercentage,
    });
    let headDiagnostics!: HeadCapDiagnostics;
    const head = applyHeadCap({
        observeDiagnostics: (value) => {
            headDiagnostics = value;
        },
        index: summaryRemovedIndex,
        protectedTailStart,
        offset,
        arcs,
        lastCompartmentEndOrdinal: ctx.lastCompartmentEndOrdinal,
        capTokens: perRunCap,
        recentOpenArcCutoff,
    });
    const servedEndOrdinal = retreatPastHostUnservedRows(messages, head.eligibleEndOrdinal, offset);
    const eligibleEndOrdinal = Math.max(
        offset,
        fenceBoundaryForCompletedToolArcs(servedEndOrdinal, arcs, 1),
    );
    const rawRangeFingerprint = computeRawRangeFingerprint(messages, offset, eligibleEndOrdinal);
    return {
        sessionId: ctx.sessionId,
        mode: ctx.mode,
        offset,
        lastCompartmentEndMessageId: ctx.lastCompartmentEndMessageId,
        offsetMessageId: boundaryMessageId(index, offset),
        protectedTailStart,
        protectedTailStartMessageId: boundaryMessageId(index, protectedTailStart),
        eligibleEndOrdinal,
        eligibleEndMessageId: boundaryMessageId(index, eligibleEndOrdinal - 1),
        rawMessageCountAtTrigger: rawMessageCount,
        rawLastMessageIdAtTrigger: boundaryMessageId(index, rawMessageCount),
        N: scaledN,
        usagePercentage,
        usageInputTokens,
        usageSource: ctx.usageSource,
        contextLimit: ctx.contextLimit,
        executeThresholdPercentage: ctx.executeThresholdPercentage,
        triggerBudget: ctx.triggerBudget,
        ...(typeof ctx.protectedTailTokens === "number"
            ? { protectedTailTokens: ctx.protectedTailTokens }
            : {}),
        priorBoundaryOrdinal: ctx.priorBoundaryOrdinal,
        migrationFloorActive: ctx.migrationFloorActive,
        emergencyTailScale: ctx.emergencyTailScale,
        recovery: ctx.recovery,
        // Left undefined when not lifted so unlifted snapshots keep their old shape.
        liftLivePromptFloor: ctx.liftLivePromptFloor === true ? true : undefined,
        providerShapeVersion: ctx.providerShapeVersion,
        cacheNamespace: ctx.cacheNamespace,
        createdAt,
        rawRangeFingerprint,
        trueRawEligibleTokens: index.rangeTokens(offset, eligibleEndOrdinal),
        summaryRemovedEligibleTokens: summaryRemovedIndex.rangeTokens(offset, eligibleEndOrdinal),
        oversizeAtomicUnit: head.oversizeAtomicUnit,
        boundaryReason,
        diagnostics: boundaryDiagnostics({
            tailTarget: target,
            usable: target.usable,
            usagePercentage,
            N: scaledN,
            triggerBudget: ctx.triggerBudget,
            capTokens: perRunCap,
            sizeWalkStart: recentOpenArcCutoff,
            protectedTailStart,
            livePromptFloor,
            head: headDiagnostics,
        }),
    };
}

function readLastCompartmentBoundary(
    db: Database,
    sessionId: string,
): { endOrdinal: number; endMessageId: string | null } {
    const row = db
        .prepare(
            `SELECT COALESCE(MAX(end_message), -1) AS max_end,
                    (SELECT end_message_id FROM compartments
                      WHERE session_id = ? ORDER BY sequence DESC LIMIT 1) AS end_message_id
               FROM compartments WHERE session_id = ?`,
        )
        .get(sessionId, sessionId) as
        | { max_end?: number | null; end_message_id?: string | null }
        | undefined;
    const endMessageId = row?.end_message_id;
    return {
        endOrdinal: typeof row?.max_end === "number" ? row.max_end : -1,
        endMessageId:
            typeof endMessageId === "string" && endMessageId.length > 0 ? endMessageId : null,
    };
}

export function resolveBoundaryContext(args: {
    db: Database;
    sessionId: string;
    mode: BoundaryMode;
    contextLimit: number;
    executeThresholdPercentage: number;
    protectedTailTokens?: number;
    usage?: BoundaryUsage | null;
    usageSource?: ResolvedBoundaryContext["usageSource"];
    emergencyTailScale?: 0.5 | 0.25;
    recovery?: boolean;
    providerShapeVersion?: "opencode-v1" | "pi-folded-v1";
    liftLivePromptFloor?: boolean;
    cacheNamespace?: string;
    /**
     * Tagger load-scoping floor (OpenCode only). When > 0, the stored-token map
     * is loaded only for tags at/above this floor (the live wire) instead of
     * scanning the whole session's tags (~100k rows → ~50ms every pass). The
     * boundary only indexes the live slice (all >= floor), and any slice message
     * the scoped map misses degrades to live tokenization of the same content,
     * so the cut point is byte-identical. Omit / 0 = full scan (Pi, recomp,
     * tests) — unchanged.
     */
    taggerFloor?: number;
    /** Pass-owned session_meta values; refreshed by the caller on the next pass. */
    protectedTailMeta?: Pick<
        ProtectedTailMeta,
        "priorBoundaryOrdinal" | "protectedTailPolicyVersion"
    >;
}): ResolvedBoundaryContext {
    const lastCompartmentBoundary = readLastCompartmentBoundary(args.db, args.sessionId);
    const lastCompartmentEndOrdinal = lastCompartmentBoundary.endOrdinal;
    const triggerBudget = deriveTriggerBudget(args.contextLimit, args.executeThresholdPercentage);
    let meta = args.protectedTailMeta ?? loadProtectedTailMeta(args.db, args.sessionId);
    let migrationFloorActive = false;
    if (meta.protectedTailPolicyVersion < 3) {
        let legacyBoundary = 1;
        try {
            legacyBoundary = getLegacyProtectedTailStartOrdinal(args.sessionId);
        } catch (error) {
            sessionLog(
                args.sessionId,
                "protected-tail migration seed fell back to ordinal 1:",
                error,
            );
        }
        const seedResult = markProtectedTailPolicyV3Seeded(
            args.db,
            args.sessionId,
            Math.max(1, legacyBoundary),
        );
        meta = seedResult;
        migrationFloorActive = seedResult.seeded;
    }
    // Durable token source: sum each message's precomputed tag token_counts so
    // the boundary indexes raw messages without re-tokenizing 60k+ messages on
    // a cold pass (the 16s→ms win). Best-effort: a store failure just falls back
    // to all-live tokenization.
    const calibration = sessionDecisionCalibration(args.db, args.sessionId);
    // Only messages above the compartment boundary enter the token index. Load
    // their owners by index, rather than materializing compacted tag history.
    const storedTokenTotalsForMessages = (
        messageIds: string[],
        messages: readonly RawMessage[] = [],
    ) => {
        try {
            const weights = getAllStatusTagTokenTotalsFlat(
                args.db,
                args.sessionId,
                args.taggerFloor ?? 0,
                calibration,
                messageIds,
            );
            return {
                totals: omitIncompleteFileTokenTotals(
                    args.db,
                    args.sessionId,
                    messages,
                    weights.totals,
                ),
                summaryRemovedTotals: weights.summaryRemovedTotals,
            };
        } catch (error) {
            sessionLog(
                args.sessionId,
                "protected-tail stored-token map unavailable (live fallback):",
                error,
            );
            return undefined;
        }
    };
    return {
        sessionId: args.sessionId,
        mode: args.mode,
        contextLimit: args.contextLimit,
        executeThresholdPercentage: args.executeThresholdPercentage,
        triggerBudget,
        ...(typeof args.protectedTailTokens === "number"
            ? { protectedTailTokens: args.protectedTailTokens }
            : {}),
        usage: args.usage ?? null,
        usageSource: args.usageSource ?? (args.usage ? "live" : "provisional-zero"),
        lastCompartmentEndOrdinal,
        lastCompartmentEndMessageId: lastCompartmentBoundary.endMessageId,
        priorBoundaryOrdinal: meta.priorBoundaryOrdinal,
        protectedTailPolicyVersion: meta.protectedTailPolicyVersion,
        migrationFloorActive,
        emergencyTailScale: args.emergencyTailScale,
        recovery: args.recovery,
        liftLivePromptFloor: args.liftLivePromptFloor,
        providerShapeVersion: args.providerShapeVersion ?? "opencode-v1",
        cacheNamespace: args.cacheNamespace ?? `opencode:${args.sessionId}`,
        storedTokenTotalsForMessages,
        calibration,
    };
}

export function resolveOpenCodeProtectedTailBoundary(
    args: Parameters<typeof resolveBoundaryContext>[0],
): ProtectedTailBoundarySnapshot {
    return resolveProtectedTailBoundary(resolveBoundaryContext(args));
}

export function resolveWrapupProtectedTailBoundary(
    args: Parameters<typeof resolveBoundaryContext>[0] & {
        messagesToKeep: number;
        anchorRawMessageCount?: number;
    },
): WrapupBoundaryPlan {
    const ctx = resolveBoundaryContext({ ...args, mode: "manual-wrapup" });
    const createdAt = ctx.createdAt ?? Date.now();
    const offset = Math.max(1, ctx.lastCompartmentEndOrdinal + 1);
    const absoluteMessageCount =
        getCachedAbsoluteMessageCount(ctx.sessionId) ??
        getRawSessionMessageOrdinalCount(ctx.sessionId);
    const messages = readRawSessionMessageRange(
        ctx.sessionId,
        Math.max(1, offset - 1),
        absoluteMessageCount,
    );
    const storedWeights = ctx.storedTokenTotalsForMessages?.(
        messages.map((m) => m.id),
        messages,
    );
    const storedTotals = storedWeights?.totals ?? ctx.storedTokenTotals;
    const storedRemovedTotals =
        storedWeights?.summaryRemovedTotals ?? ctx.storedSummaryRemovedTokenTotals;
    const index = buildTrueRawTokenIndex(ctx.sessionId, messages, {
        providerShapeVersion: ctx.providerShapeVersion,
        cacheNamespace: ctx.cacheNamespace,
        calibration: ctx.calibration,
        absoluteMessageCount,
        storedTotalForMessage: storedTotals
            ? (m) => {
                  const value = storedTotals?.get(m.id);
                  return value === undefined ? null : value;
              }
            : undefined,
    });
    const summaryRemovedIndex = buildTrueRawTokenIndex(ctx.sessionId, messages, {
        providerShapeVersion: ctx.providerShapeVersion,
        cacheNamespace: ctx.cacheNamespace,
        calibration: ctx.calibration,
        absoluteMessageCount,
        measure: "summary-removed",
        storedTotalForMessage: storedRemovedTotals
            ? (m) => storedRemovedTotals.get(m.id) ?? null
            : undefined,
    });
    const rawMessageCount = index.rawMessageCount;
    const anchorRawMessageCount = Math.max(
        0,
        Math.min(rawMessageCount, Math.floor(args.anchorRawMessageCount ?? rawMessageCount)),
    );
    const usagePercentage = clampPercentage(ctx.usage?.percentage ?? 0);
    const usageInputTokens = Math.max(0, Math.round(ctx.usage?.inputTokens ?? 0));

    // The keep watermark counts RAW messages (any role), not user turns: in
    // agentic sessions one user turn can span 100+ tool messages, so a
    // user-turn count would keep an unbounded token tail and defeat the
    // pre-model-switch use case. Raw counting gives a bounded, predictable
    // keep; the arc fence and user-boundary snap below still keep the actual
    // cut safe.
    const rawMessagesAboveLastCompartment = Math.max(0, anchorRawMessageCount - offset + 1);
    const keep = Math.max(1, Math.floor(args.messagesToKeep));

    let targetProtectedTailStart = offset;
    let boundaryReason = "manual-wrapup-empty";
    if (rawMessageCount === 0 || rawMessagesAboveLastCompartment <= keep) {
        targetProtectedTailStart = offset;
        boundaryReason =
            rawMessageCount === 0 ? "manual-wrapup-empty" : "manual-wrapup-within-keep";
    } else {
        targetProtectedTailStart = anchorRawMessageCount - keep + 1;
        boundaryReason = "manual-wrapup-keep-watermark";
        const arcs = buildToolArcs(messages);
        const fenced = fenceWrapupBoundaryForToolArcs({
            candidate: targetProtectedTailStart,
            arcs,
            lastCompartmentEndOrdinal: ctx.lastCompartmentEndOrdinal,
        });
        if (fenced !== targetProtectedTailStart) boundaryReason = "manual-wrapup-tool-arc";
        targetProtectedTailStart = fenced;
        const snapped = snapWrapupBoundaryToUser({
            messages,
            index,
            candidate: targetProtectedTailStart,
            offset,
            triggerBudget: ctx.triggerBudget,
        });
        if (snapped !== targetProtectedTailStart) boundaryReason = "manual-wrapup-user-snap";
        targetProtectedTailStart = snapped;
        const refenced = fenceWrapupBoundaryForToolArcs({
            candidate: targetProtectedTailStart,
            arcs,
            lastCompartmentEndOrdinal: ctx.lastCompartmentEndOrdinal,
        });
        // User snapping can move from a later tool invocation to an earlier queued
        // user turn that sits inside another closed tool arc. Re-fence after the
        // snap; the fence helper iterates so overlapping arcs move to a stable
        // invocation boundary instead of splitting an invocation/result pair.
        if (refenced !== targetProtectedTailStart) boundaryReason = "manual-wrapup-tool-arc";
        targetProtectedTailStart = refenced;
    }

    targetProtectedTailStart = clampOrdinal(targetProtectedTailStart, rawMessageCount);
    // The user snap above makes the wrapup end on the row before a user turn,
    // which on OpenCode 2 is often an instruction-update row the host never
    // serves by id. Keep such rows in the kept tail so the boundary is servable.
    targetProtectedTailStart = retreatPastHostUnservedRows(
        messages,
        targetProtectedTailStart,
        offset,
    );
    const target = deriveProtectedTailTokenTarget({
        contextLimit: ctx.contextLimit,
        executeThresholdPercentage: ctx.executeThresholdPercentage,
        usagePercentage,
        triggerBudget: ctx.triggerBudget,
        protectedTailTokens: ctx.protectedTailTokens,
        sessionId: ctx.sessionId,
    });
    const perRunCap = selectPerRunCap({
        usagePercentage,
        N: target.N,
        contextLimit: ctx.contextLimit,
        executeThresholdPercentage: ctx.executeThresholdPercentage,
    });
    let headDiagnostics!: HeadCapDiagnostics;
    const head = applyHeadCap({
        observeDiagnostics: (value) => {
            headDiagnostics = value;
        },
        index: summaryRemovedIndex,
        protectedTailStart: targetProtectedTailStart,
        offset,
        arcs: buildToolArcs(messages),
        lastCompartmentEndOrdinal: ctx.lastCompartmentEndOrdinal,
        capTokens: perRunCap,
        recentOpenArcCutoff: targetProtectedTailStart,
    });
    const eligibleEndOrdinal = retreatPastHostUnservedRows(
        messages,
        Math.min(head.eligibleEndOrdinal, targetProtectedTailStart),
        offset,
    );
    const rawRangeFingerprint = computeRawRangeFingerprint(messages, offset, eligibleEndOrdinal);
    const snapshot: ProtectedTailBoundarySnapshot = {
        sessionId: ctx.sessionId,
        mode: "manual-wrapup",
        offset,
        lastCompartmentEndMessageId: ctx.lastCompartmentEndMessageId,
        offsetMessageId: boundaryMessageId(index, offset),
        protectedTailStart: targetProtectedTailStart,
        protectedTailStartMessageId: boundaryMessageId(index, targetProtectedTailStart),
        eligibleEndOrdinal,
        eligibleEndMessageId: boundaryMessageId(index, eligibleEndOrdinal - 1),
        rawMessageCountAtTrigger: rawMessageCount,
        rawLastMessageIdAtTrigger: boundaryMessageId(index, rawMessageCount),
        N: keep,
        usagePercentage,
        usageInputTokens,
        usageSource: ctx.usageSource,
        contextLimit: ctx.contextLimit,
        executeThresholdPercentage: ctx.executeThresholdPercentage,
        triggerBudget: ctx.triggerBudget,
        priorBoundaryOrdinal: ctx.priorBoundaryOrdinal,
        migrationFloorActive: ctx.migrationFloorActive,
        emergencyTailScale: ctx.emergencyTailScale,
        providerShapeVersion: ctx.providerShapeVersion,
        cacheNamespace: ctx.cacheNamespace,
        createdAt,
        rawRangeFingerprint,
        trueRawEligibleTokens: index.rangeTokens(offset, targetProtectedTailStart),
        summaryRemovedEligibleTokens: summaryRemovedIndex.rangeTokens(offset, eligibleEndOrdinal),
        oversizeAtomicUnit: head.oversizeAtomicUnit,
        boundaryReason,
        diagnostics: boundaryDiagnostics({
            tailTarget: target,
            usable: target.usable,
            usagePercentage,
            N: target.N,
            triggerBudget: ctx.triggerBudget,
            capTokens: perRunCap,
            sizeWalkStart: Math.max(offset, anchorRawMessageCount - keep + 1),
            protectedTailStart: targetProtectedTailStart,
            livePromptFloor: {
                ordinal: null,
                from: targetProtectedTailStart,
                to: targetProtectedTailStart,
            },
            head: headDiagnostics,
        }),
    };
    return {
        snapshot,
        rawMessagesAboveLastCompartment,
        anchorRawMessageCount,
        targetProtectedTailStart,
        targetEligibleEndOrdinal: targetProtectedTailStart,
    };
}

export function getRawHistoryEligibility(db: Database, sessionId: string): RawHistoryEligibility {
    const lastCompartmentEnd = getLastCompartmentEndMessage(db, sessionId);
    const offset = Math.max(1, lastCompartmentEnd + 1);
    // When a tail-only slice is primed in scope, its `.length` is the tail size,
    // not the absolute total — read the stashed absolute count instead. Without a
    // tail slice (whole-session array or Pi provider) this is null and we use the
    // array length exactly as before.
    const absoluteCount = getCachedAbsoluteMessageCount(sessionId);
    const rawMessageCount = absoluteCount ?? getRawSessionMessageOrdinalCount(sessionId);
    return {
        lastCompartmentEnd,
        offset,
        rawMessageCount,
        hasRawBeyondLastCompartment: rawMessageCount >= offset,
    };
}

export function hasProtectedEligibleHead(snapshot: ProtectedTailBoundarySnapshot): boolean {
    return snapshot.offset < snapshot.protectedTailStart;
}

export function hasRunnableCompartmentWindow(snapshot: ProtectedTailBoundarySnapshot): boolean {
    if (snapshot.offset >= snapshot.protectedTailStart) return false;
    if (snapshot.eligibleEndOrdinal <= snapshot.offset) return false;
    if (
        snapshot.recovery ||
        snapshot.usagePercentage >= 95 ||
        snapshot.mode === "manual-wrapup" ||
        snapshot.mode === "manual-full-recomp"
    )
        return true;
    const forceMaterializationPercentage = escalationBands(
        snapshot.executeThresholdPercentage,
    ).forceMaterializationPercentage;
    if (snapshot.usagePercentage >= forceMaterializationPercentage || snapshot.emergencyTailScale) {
        // contextLimit is the resolved usable window, also passed to execute reclaim.
        // Use the historian's per-run text/input budget accounting: a large tool
        // result must not make a tiny narratable head justify a routine rewrite.
        return snapshot.summaryRemovedEligibleTokens >= snapshot.contextLimit * 0.02;
    }
    return snapshot.eligibleEndOrdinal > snapshot.offset;
}

/**
 * The ordinals whose message ids {@link validateBoundarySnapshot} compares with
 * the snapshot, with the snapshot's expected id and a label for the log.
 */
export function boundarySnapshotIdChecks(
    snapshot: ProtectedTailBoundarySnapshot,
): Array<[number, string | null, string]> {
    const checks: Array<[number, string | null, string]> = [
        [snapshot.offset, snapshot.offsetMessageId, "offset"],
        [snapshot.rawMessageCountAtTrigger, snapshot.rawLastMessageIdAtTrigger, "last"],
    ];
    if (snapshot.protectedTailStart <= snapshot.rawMessageCountAtTrigger) {
        checks.push([
            snapshot.protectedTailStart,
            snapshot.protectedTailStartMessageId,
            "protectedTailStart",
        ]);
    }
    if (snapshot.eligibleEndOrdinal > snapshot.offset) {
        checks.push([
            snapshot.eligibleEndOrdinal - 1,
            snapshot.eligibleEndMessageId,
            "eligibleEnd",
        ]);
    }
    return checks;
}

export function validateBoundarySnapshot(args: {
    db: Database;
    snapshot: ProtectedTailBoundarySnapshot;
    currentContextLimit?: number;
    /**
     * The current message id at every ordinal {@link boundarySnapshotIdChecks}
     * lists, read exactly for this validation on a worker thread so the thread
     * that serves requests does not scan the session. Without it the ids are
     * read here, synchronously.
     */
    exactIds?: ReadonlyMap<number, string | null>;
}): BoundarySnapshotValidationResult {
    const { snapshot, exactIds } = args;
    return validateBoundarySnapshotFromSource(snapshot, {
        currentContextLimit: args.currentContextLimit,
        count: () => getRawSessionMessageOrdinalCount(snapshot.sessionId),
        idAt: (ordinal) => {
            if (!exactIds)
                return (
                    readRawSessionMessageIdOrdinalsForRange(snapshot.sessionId, ordinal, ordinal)
                        .keys()
                        .next().value ?? null
                );
            const id = exactIds.get(ordinal);
            if (id === undefined)
                throw new Error(`boundary validation was given no exact id for ordinal ${ordinal}`);
            return id;
        },
        offset: () => Math.max(1, getLastCompartmentEndMessage(args.db, snapshot.sessionId) + 1),
        fingerprint: () =>
            computeRawRangeFingerprint(
                readRawSessionMessageRange(
                    snapshot.sessionId,
                    snapshot.offset,
                    snapshot.eligibleEndOrdinal - 1,
                ),
                snapshot.offset,
                snapshot.eligibleEndOrdinal,
            ),
    });
}

export function validateBoundarySnapshotFromSource(
    snapshot: ProtectedTailBoundarySnapshot,
    source: {
        currentContextLimit?: number;
        count(): number;
        idAt(ordinal: number): string | null;
        offset(): number;
        fingerprint(): string;
    },
): BoundarySnapshotValidationResult {
    if (source.currentContextLimit && source.currentContextLimit !== snapshot.contextLimit) {
        return {
            ok: false,
            reason: "model_or_limit_changed",
            detail: `context limit changed from ${snapshot.contextLimit} to ${source.currentContextLimit}`,
        };
    }
    const currentRawMessageCount = source.count();
    if (snapshot.rawMessageCountAtTrigger > currentRawMessageCount) {
        return { ok: false, reason: "stale_snapshot", detail: "raw message count shrank" };
    }
    for (const [ordinal, expected, label] of boundarySnapshotIdChecks(snapshot)) {
        if (expected !== source.idAt(ordinal)) {
            return {
                ok: false,
                reason: "stale_snapshot",
                detail: `${label} ordinal ${ordinal} id changed`,
            };
        }
    }
    // Apply the SAME clamp the resolver applies (`offset = Math.max(1, end+1)`,
    // line ~328): a zero-compartment session has lastCompartmentEnd = -1, so
    // the unclamped expectation (0) would mismatch the clamped snapshot offset
    // (1) and permanently reject every FIRST-compartment snapshot as stale —
    // a fresh session could never publish its first compartment.
    const expectedOffset = source.offset();
    if (expectedOffset !== snapshot.offset) {
        return {
            ok: false,
            reason: "stale_snapshot",
            detail: `last compartment moved: offset ${snapshot.offset} -> ${expectedOffset}`,
        };
    }
    if (source.fingerprint() !== snapshot.rawRangeFingerprint) {
        return { ok: false, reason: "stale_snapshot", detail: "raw range fingerprint changed" };
    }
    return { ok: true };
}

export function recordHighPressureNoEligibleHead(
    db: Database,
    snapshot: ProtectedTailBoundarySnapshot,
): number {
    const forceMaterializationPercentage = escalationBands(
        snapshot.executeThresholdPercentage,
    ).forceMaterializationPercentage;
    if (snapshot.usagePercentage < forceMaterializationPercentage && !snapshot.emergencyTailScale) {
        return 0;
    }
    return recordProtectedTailNoEligibleHead(db, snapshot.sessionId);
}

export function resetHighPressureNoEligibleHead(db: Database, sessionId: string): void {
    resetProtectedTailNoEligibleHead(db, sessionId);
}

export function createDefaultBoundarySnapshotForTests(
    sessionId: string,
): ProtectedTailBoundarySnapshot {
    const messages = readRawSessionMessages(sessionId);
    const rawMessageCount = messages.length;
    const protectedTailStart = Math.max(
        1,
        Math.min(rawMessageCount + 1, getLegacyProtectedTailStartOrdinal(sessionId)),
    );
    // Real true-raw sum over the eligible head — the trigger semantics under
    // test (tail_size vs TC, isMeaningful) depend on this being the genuine
    // tool-output-inclusive size, not a hardcoded 0 (which made tests of the
    // true-raw/TC distinction pass vacuously).
    const index = buildTrueRawTokenIndex(sessionId, messages, {
        providerShapeVersion: "opencode-v1",
        cacheNamespace: `test:${sessionId}`,
    });
    const trueRawEligibleTokens = index.rangeTokens(1, protectedTailStart);
    const summaryRemovedEligibleTokens = buildTrueRawTokenIndex(sessionId, messages, {
        providerShapeVersion: "opencode-v1",
        cacheNamespace: `test:${sessionId}`,
        measure: "summary-removed",
    }).rangeTokens(1, protectedTailStart);
    const messageIdAt = (ordinal: number): string | null =>
        messages.find((message) => message.ordinal === ordinal)?.id ?? null;
    return {
        sessionId,
        mode: "incremental-runner",
        offset: 1,
        offsetMessageId: messageIdAt(1),
        protectedTailStart,
        protectedTailStartMessageId: messageIdAt(protectedTailStart),
        eligibleEndOrdinal: protectedTailStart,
        eligibleEndMessageId: messageIdAt(protectedTailStart - 1),
        rawMessageCountAtTrigger: rawMessageCount,
        rawLastMessageIdAtTrigger: messageIdAt(rawMessageCount),
        N: 0,
        usagePercentage: 0,
        usageInputTokens: 0,
        usageSource: "provisional-zero",
        contextLimit: 128_000,
        executeThresholdPercentage: 65,
        triggerBudget: deriveTriggerBudget(128_000, 65),
        priorBoundaryOrdinal: protectedTailStart,
        migrationFloorActive: false,
        providerShapeVersion: "opencode-v1",
        cacheNamespace: `test:${sessionId}`,
        createdAt: Date.now(),
        rawRangeFingerprint: "",
        trueRawEligibleTokens,
        summaryRemovedEligibleTokens,
        oversizeAtomicUnit: false,
        boundaryReason: "test-legacy",
    };
}
