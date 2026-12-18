import {
    acquireCompartmentLease,
    COMPARTMENT_LEASE_RENEWAL_MS,
    getCompartmentLeaseBlocker,
    releaseCompartmentLease,
    releaseCompartmentLeaseBestEffort,
    renewCompartmentLease,
} from "../../features/magic-context/compartment-lease";
import {
    getLastCompartmentEndMessage,
    getLastCompartmentEndMessageId,
} from "../../features/magic-context/compartment-storage";
import {
    drainHistoryHealQueue,
    getHistoryHealQueue,
} from "../../features/magic-context/history-heal-queue";
import { isWrapupInProgress, updateSessionMeta } from "../../features/magic-context/storage-meta";
import { sessionLog } from "../../shared/logger";
import { withoutSqliteTransformPass } from "../../shared/sqlite";
import { runCompartmentAgent } from "./compartment-runner-incremental";
import {
    executePartialRecompInternal,
    type PartialRecompRange,
} from "./compartment-runner-partial-recomp";
import { executeContextRecompInternal } from "./compartment-runner-recomp";
import type {
    CompartmentRunnerDeps,
    HiddenCompartmentRunnerDeps,
} from "./compartment-runner-types";
import type { HistorianRunProgress } from "./historian-failure-report";
import type { ProtectedTailBoundarySnapshot } from "./protected-tail-boundary";
import {
    primeTailRawMessageCache,
    rawMessageWorkerSource,
    withRawSessionMessageCache,
} from "./read-session-chunk";

/**
 * A run that mutates compartment state. Its start and end times, and the
 * chunk an incremental run summarizes, let a pass that waited for it say
 * what the run was doing (see describeHistorianJoinRefusal).
 */
export interface ActiveCompartmentRun extends HistorianRunProgress {
    promise: Promise<void>;
    published: boolean;
    kind?: "incremental" | "recomp" | "wrapup" | "other";
    /** Budget already spent joining this run; later passes must not wait again. */
    inlineJoinTimedOutBudgetMs?: number;
    /** A settled run may still be referenced by a transform adopting its publication. */
    settled?: boolean;
    /**
     * Set to true once the 95%-emergency user-facing notification has been
     * dispatched for this run. Prevents the notification from re-firing on
     * every subsequent transform pass while the same compartment run is
     * still active — which would otherwise persist a fresh ignored user
     * message every pass and drive OpenCode's runLoop break condition false.
     */
    notificationSent?: boolean;
}

const activeRuns = new Map<string, ActiveCompartmentRun>();

export function getActiveCompartmentRun(sessionId: string): ActiveCompartmentRun | undefined {
    return activeRuns.get(sessionId);
}

export function markActiveCompartmentRunPublished(sessionId: string): void {
    const activeRun = activeRuns.get(sessionId);
    if (activeRun) activeRun.published = true;
}

/**
 * Register a compartment-state-mutating promise with the active-runs map.
 *
 * Use this to serialize background compressor runs against historian/recomp
 * runs: both read-modify-write compartment rows, and while SQLite serializes
 * individual statements it does NOT serialize multi-step update cycles. If a
 * historian starts while a background compressor is still running, either
 * side's final write can overwrite the other's work.
 *
 * The registered promise is cleared from activeRuns on settle so later passes
 * can start a new run. If a run is already registered for the session, the
 * caller is expected to have checked getActiveCompartmentRun() first and
 * bailed — this function will overwrite silently if called anyway, which is
 * the desired behavior for the retry path.
 */
export function registerActiveCompartmentRun(
    sessionId: string,
    promise: Promise<void>,
    kind: ActiveCompartmentRun["kind"] = "other",
): ActiveCompartmentRun {
    const activeRun: ActiveCompartmentRun = {
        promise: Promise.resolve(),
        published: false,
        kind,
        startedAt: Date.now(),
    };
    const wrapped = promise.finally(() => {
        activeRun.settled = true;
        activeRun.endedAt = Date.now();
        // Only clear if this is still the current entry (another run may have
        // replaced us if the caller overwrote; don't stomp the replacement).
        if (activeRuns.get(sessionId)?.promise === wrapped) {
            activeRuns.delete(sessionId);
        }
    });
    activeRun.promise = wrapped;
    activeRuns.set(sessionId, activeRun);
    return activeRun;
}

function withPublishedCallback<T extends HiddenCompartmentRunnerDeps>(deps: T): T {
    return {
        ...deps,
        onCompartmentStatePublished: (sid) => {
            markActiveCompartmentRunPublished(sid);
            deps.onCompartmentStatePublished?.(sid);
        },
    };
}

function startLeaseRenewal(
    deps: HiddenCompartmentRunnerDeps,
    holderId: string,
): ReturnType<typeof setInterval> {
    return inRootAsyncContext(() =>
        setInterval(() => {
            try {
                if (!renewCompartmentLease(deps.db, deps.sessionId, holderId)) {
                    sessionLog(
                        deps.sessionId,
                        "compartment lease renewal failed; publish will be skipped if holder is stale",
                    );
                }
            } catch (err) {
                // A missed renewal is safe because the compartment lease has a five-minute TTL.
                sessionLog(
                    deps.sessionId,
                    `compartment lease renewal threw; publish will be skipped if holder is stale (${err instanceof Error ? err.message : String(err)})`,
                );
            }
        }, COMPARTMENT_LEASE_RENEWAL_MS),
    );
}

/** Historian work and its lease timers remain background work even when a pass starts them. */
export function startCompartmentAgent(
    deps: HiddenCompartmentRunnerDeps,
    runAgent: typeof runCompartmentAgent = runCompartmentAgent,
    prepareBoundary?: () => ProtectedTailBoundarySnapshot | null,
): void {
    withoutSqliteTransformPass(() =>
        startBackgroundCompartmentAgent(deps, runAgent, prepareBoundary),
    );
}

function startBackgroundCompartmentAgent(
    deps: HiddenCompartmentRunnerDeps,
    runAgent: typeof runCompartmentAgent,
    prepareBoundary?: () => ProtectedTailBoundarySnapshot | null,
): void {
    // Intentional: this check-then-set is safe in Bun's single-threaded event loop.
    // The synchronous code between activeRuns.get() and activeRuns.set() cannot interleave,
    // so another start for the same session cannot sneak in here.
    const existing = activeRuns.get(deps.sessionId);
    if (existing) {
        return;
    }

    if (isWrapupInProgress(deps.db, deps.sessionId)) {
        // /ctx-wrapup owns compartment-state publication while this marker is live.
        // The marker has a five-minute TTL renewed by wrapup, so a crashed wrapup
        // self-expires instead of suppressing trigger-fired historian runs forever.
        sessionLog(deps.sessionId, "compartment agent skipped: /ctx-wrapup is active");
        updateSessionMeta(deps.db, deps.sessionId, { compartmentInProgress: false });
        return;
    }

    const holderId = crypto.randomUUID();
    const lease = acquireCompartmentLease(deps.db, deps.sessionId, holderId);
    if (!lease) {
        const blocker = getCompartmentLeaseBlocker(deps.db, deps.sessionId);
        sessionLog(
            deps.sessionId,
            blocker
                ? `compartment agent skipped: compartment lease held by another process (holder=${blocker.holderId} pid=${blocker.ownerPid ?? "unknown"} expiresAt=${blocker.expiresAt})`
                : "compartment agent skipped: compartment lease held by another process (owner unavailable after acquisition race)",
        );
        // The DB lease is the cross-process authority. If this process set the
        // start-intent flag but did not win the lease, no local run will clear it;
        // release the intent so later passes can retry instead of starving.
        updateSessionMeta(deps.db, deps.sessionId, { compartmentInProgress: false });
        return;
    }
    if (isWrapupInProgress(deps.db, deps.sessionId)) {
        // Close the cross-process check/lease race: /ctx-wrapup may have published
        // its marker after the first check but before this process won the lease.
        sessionLog(deps.sessionId, "compartment agent skipped: /ctx-wrapup became active");
        releaseCompartmentLease(deps.db, deps.sessionId, holderId);
        updateSessionMeta(deps.db, deps.sessionId, { compartmentInProgress: false });
        return;
    }

    const renewal = startLeaseRenewal(deps, holderId);

    const activeRun: ActiveCompartmentRun = {
        promise: Promise.resolve(),
        published: false,
        kind: "incremental",
        startedAt: Date.now(),
    };
    // Track the real underlying promise — NOT a raced wrapper.
    // This ensures activeRuns.has(sessionId) stays true until the historian run
    // actually completes, preventing duplicate runs even if an external await times out.
    const runnerDeps = withPublishedCallback({
        ...deps,
        compartmentLeaseHolderId: holderId,
        onChunkSelected: (chunk) => {
            activeRun.chunk = chunk;
            deps.onChunkSelected?.(chunk);
        },
    });
    // An async function executes its synchronous prefix immediately. Yield a whole
    // event-loop turn, not a microtask, so the awaiting transform can finish before
    // raw-history reads, boundary validation and prompt fitting begin.
    // The timer only resolves the promise; the .then callback retains the caller's async context.
    const promise = new Promise<void>((resolve) => inRootAsyncContext(() => setTimeout(resolve, 0)))
        .then(async () => {
            // Disposal can remove the history provider before this timer fires.
            if (deps.isHistorianInstanceDisposed?.()) {
                updateSessionMeta(deps.db, deps.sessionId, { compartmentInProgress: false });
                return;
            }
            if (getHistoryHealQueue(deps.db, deps.sessionId).length) {
                // Repair old gaps under the existing lease before taking another incremental snapshot.
                // Publication queues the existing structural m[0] mutation for the next pass.
                await drainHistoryHealQueue(deps.db, deps.sessionId, async (range) => {
                    let published = false;
                    await executePartialRecompInternal(
                        {
                            ...runnerDeps,
                            onCompartmentStatePublished: (id) => {
                                published = true;
                                runnerDeps.onCompartmentStatePublished?.(id);
                            },
                        },
                        range,
                        { preserveCachedPrefix: true },
                    );
                    return published;
                });
                updateSessionMeta(deps.db, deps.sessionId, { compartmentInProgress: false });
                return;
            }
            return withRawSessionMessageCache(() => {
                const snapshot = deps.boundarySnapshot;
                try {
                    if (
                        !rawMessageWorkerSource(deps.sessionId)?.historian ||
                        (prepareBoundary && !snapshot)
                    )
                        primeTailRawMessageCache({
                            sessionId: deps.sessionId,
                            lastCompartmentEnd:
                                snapshot?.lastCompartmentEndMessageId !== undefined
                                    ? snapshot.offset - 1
                                    : getLastCompartmentEndMessage(deps.db, deps.sessionId),
                            anchorMessageId:
                                snapshot?.lastCompartmentEndMessageId !== undefined
                                    ? snapshot.lastCompartmentEndMessageId
                                    : getLastCompartmentEndMessageId(deps.db, deps.sessionId),
                        });
                } catch (error) {
                    sessionLog(
                        deps.sessionId,
                        "compartment agent: tail prime failed (non-fatal):",
                        error,
                    );
                }
                if (prepareBoundary) {
                    const boundary = prepareBoundary();
                    if (!boundary) {
                        updateSessionMeta(deps.db, deps.sessionId, {
                            compartmentInProgress: false,
                        });
                        return;
                    }
                    runnerDeps.boundarySnapshot = boundary;
                }
                return runAgent(runnerDeps);
            });
        })
        .catch((err) => {
            sessionLog(deps.sessionId, "compartment agent: unhandled rejection:", err);
            // Ensure compartmentInProgress is cleared on any failure
            try {
                updateSessionMeta(deps.db, deps.sessionId, { compartmentInProgress: false });
            } catch {
                // best effort
            }
        })
        .finally(() => {
            // The `.catch` above has already run by the time this finalizer executes,
            // so anything thrown here would reject a promise nobody awaits. Contain
            // every step: cleanup must never become an unhandled rejection.
            activeRun.endedAt = Date.now();
            try {
                clearInterval(renewal);
                releaseCompartmentLeaseBestEffort(deps.db, deps.sessionId, holderId, sessionLog);
                if (activeRuns.get(deps.sessionId)?.promise === promise) {
                    activeRuns.delete(deps.sessionId);
                }
            } catch (err) {
                sessionLog(deps.sessionId, "compartment agent: finalizer failed:", err);
            }
        });
    activeRun.promise = promise;
    activeRuns.set(deps.sessionId, activeRun);
}

export interface ExecuteContextRecompOptions {
    /**
     * Optional partial range (inclusive raw message ordinals). When provided,
     * runs partial recomp — snaps to enclosing compartment boundaries and
     * rebuilds only the matching compartments, preserving prior/tail
     * compartments and all session facts.
     *
     * When omitted, runs full recomp from message 1 to the protected tail,
     * replacing all compartments and facts.
     */
    range?: PartialRecompRange;
    /** @internal Exercises the lease/marker race without delaying production callers. */
    onLeaseAcquired?: () => void;
}

export interface ExecuteContextRecompResult {
    message: string;
    published: boolean;
}

export async function executeContextRecompWithResult(
    deps: CompartmentRunnerDeps,
    options: ExecuteContextRecompOptions = {},
): Promise<ExecuteContextRecompResult> {
    const { sessionId } = deps;
    if (isWrapupInProgress(deps.db, sessionId)) {
        return {
            message:
                "## Magic Recomp — Skipped\n\n/ctx-wrapup is already compacting this session. Wait for it to finish, then try `/ctx-recomp` again.",
            published: false,
        };
    }
    if (activeRuns.has(sessionId)) {
        return {
            // "— Skipped" suffix so isRecompFailure() (string-based callers) treats
            // this as a non-success and never proceeds to migration / "complete"
            // on it (dogfood 2026-05-30). The `published:false` flag is the robust
            // primary signal; this heading is defense-in-depth.
            message:
                "## Magic Recomp — Skipped\n\nHistorian is already running for this session. Wait for it to finish, then try `/ctx-recomp` again.",
            published: false,
        };
    }

    const holderId = crypto.randomUUID();
    const lease = acquireCompartmentLease(deps.db, sessionId, holderId);
    if (!lease) {
        sessionLog(sessionId, "recomp skipped: compartment lease held by another process");
        return {
            message:
                "## Magic Recomp — Skipped\n\nAnother process is already mutating compartment state for this session. Wait for it to finish, then try `/ctx-recomp` again.",
            published: false,
        };
    }
    options.onLeaseAcquired?.();
    if (isWrapupInProgress(deps.db, sessionId)) {
        // Close the marker/lease race: wrapup publishes its durable ownership
        // marker before it waits for the compartment lease, so a recomp that
        // checked early can still win the lease after wrapup has started.
        sessionLog(sessionId, "recomp skipped: /ctx-wrapup became active");
        releaseCompartmentLease(deps.db, sessionId, holderId);
        return {
            message:
                "## Magic Recomp — Skipped\n\n/ctx-wrapup is already compacting this session. Wait for it to finish, then try `/ctx-recomp` again.",
            published: false,
        };
    }
    const renewal = startLeaseRenewal(deps, holderId);
    const runnerDeps = withPublishedCallback({ ...deps, compartmentLeaseHolderId: holderId });
    const promise = options.range
        ? executePartialRecompInternal(runnerDeps, options.range)
        : executeContextRecompInternal(runnerDeps);
    const wrappedPromise = promise
        .then(() => undefined)
        .catch((err) => {
            sessionLog(sessionId, "compartment agent: recomp unhandled rejection:", err);
        });
    activeRuns.set(sessionId, { promise: wrappedPromise, published: false, kind: "recomp" });
    try {
        const message = await promise;
        // B1 (dogfood 2026-05-30): log EVERY recomp outcome here — this wraps all
        // ~12 return paths in the runner, so a silently-non-publishing recomp is
        // now always diagnosable from the log. The returned message carries the
        // reason inline (e.g. "## Magic Recomp — Failed\n\n<reason>").
        const published = activeRuns.get(sessionId)?.published === true;
        const outcomeSummary = message.replace(/\s+/g, " ").trim().slice(0, 240);
        sessionLog(sessionId, `recomp finished (published=${published}): ${outcomeSummary}`);
        return {
            message,
            published,
        };
    } finally {
        clearInterval(renewal);
        releaseCompartmentLease(deps.db, sessionId, holderId);
        if (activeRuns.get(sessionId)?.promise === wrappedPromise) {
            activeRuns.delete(sessionId);
        }
    }
}

export async function executeContextRecomp(
    deps: CompartmentRunnerDeps,
    options: ExecuteContextRecompOptions = {},
): Promise<string> {
    return (await executeContextRecompWithResult(deps, options)).message;
}

export { runCompartmentAgent } from "./compartment-runner-incremental";
export type { PartialRecompRange } from "./compartment-runner-partial-recomp";

import { inRootAsyncContext } from "../../shared/sqlite";
