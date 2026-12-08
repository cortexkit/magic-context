import {
    getProtectedTailDrainBudgetSkip,
    type ProtectedTailDrainSkip,
} from "../../features/magic-context/storage-meta-persisted";
import { sessionLog } from "../../shared/logger";
import type { Database } from "../../shared/sqlite";
import { deriveProtectedTailTokenTarget, selectPerRunCap } from "./protected-tail-boundary";

const loggedWindows = new WeakMap<Database, Map<string, number>>();

export type HistorianDrainSkipReporter = (skip: ProtectedTailDrainSkip) => void;

/** A pass may try several admission paths; the first quota refusal explains them all. */
export function reportProviderRecoveryDrainSkip(sessionId: string): HistorianDrainSkipReporter {
    let logged = false;
    return (skip) => {
        if (logged) return;
        logged = true;
        sessionLog(
            sessionId,
            `historian skip during provider recovery: ${skip.reason}; next eligible at ${new Date(skip.nextEligibleAt).toISOString()}`,
        );
    };
}

/** Keep the quota's cap independent of how much raw history the boundary protects. */
export function resolveHistorianDrainBudgetGeometry(args: {
    contextLimit: number;
    executeThresholdPercentage: number;
    usagePercentage: number;
    protectedTailTokens?: number;
    sessionId?: string;
}): { usable: number; perRunCap: number } {
    const target = deriveProtectedTailTokenTarget(args);
    return { usable: target.usable, perRunCap: selectPerRunCap({ ...args, N: target.N }) };
}

/** Avoid raw-history reads and prompt fitting when the persisted limiter cannot admit a run. */
export function isHistorianDrainBudgetSpent(args: {
    db: Database;
    sessionId: string;
    contextLimit: number;
    executeThresholdPercentage: number;
    usagePercentage: number;
    now?: number;
    reportSkip?: HistorianDrainSkipReporter;
    recoveryUsagePercentage?: number;
    protectedTailTokens?: number;
}): boolean {
    const usagePercentage = args.recoveryUsagePercentage ?? args.usagePercentage;
    const state = getProtectedTailDrainBudgetSkip({
        ...args,
        usagePercentage,
        providerRecovery: args.recoveryUsagePercentage !== undefined,
        ...resolveHistorianDrainBudgetGeometry({ ...args, usagePercentage }),
    });
    if (!state) return false;
    if (args.reportSkip) {
        args.reportSkip(state);
        return true;
    }
    let windows = loggedWindows.get(args.db);
    if (!windows) {
        windows = new Map();
        loggedWindows.set(args.db, windows);
    }
    if (windows.get(args.sessionId) !== state.resetsAt) {
        windows.set(args.sessionId, state.resetsAt);
        sessionLog(
            args.sessionId,
            `historian skip: internal drain budget spent (${state.spentTokens}/${state.limitTokens} tokens); next eligible at ${new Date(state.nextEligibleAt).toISOString()}`,
        );
    }
    return true;
}
