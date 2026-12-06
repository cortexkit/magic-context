import { isCompartmentLeaseHeld } from "../../features/magic-context/compartment-lease";
import { clearRecompStaging } from "../../features/magic-context/compartment-storage";
import { incrementHistorianFailure } from "../../features/magic-context/storage";
import type { ToolExpansionMap } from "../../shared/historian-tool-template";
import type { Database } from "../../shared/sqlite";
import {
    digestHistorianInputMessage,
    matchesRenderedHistorianInput,
    type ReadHistorianInputRange,
    type SessionChunk,
} from "./read-session-chunk";
import type { RawMessage } from "./read-session-raw";

export type MessageInputDigests = Map<number, { digest: string; expandTools?: ToolExpansionMap }>;
type SummaryRange = { startMessage: number; endMessage: number };

export function retainHistorianInputDigests(
    target: MessageInputDigests,
    chunk: SessionChunk,
    summaries: readonly SummaryRange[],
    expandTools?: ToolExpansionMap,
): void {
    for (const { startMessage, endMessage } of summaries) {
        for (let ordinal = startMessage; ordinal <= endMessage; ordinal++) {
            const digest = chunk.inputDigests?.get(ordinal);
            if (digest !== undefined) target.set(ordinal, { digest, expandTools });
        }
    }
}

export function createHistorianInputCheck(expected: MessageInputDigests) {
    const remaining = new Map(expected);
    const observe = (message: RawMessage): boolean => {
        const before = remaining.get(message.ordinal);
        if (before && before.digest === digestHistorianInputMessage(message, before.expandTools)) {
            remaining.delete(message.ordinal);
        }
        return true;
    };
    return { observe, matches: () => remaining.size === 0 };
}

export type HistorianInputWindow = {
    start: number;
    end: number;
    expected: ReadonlyMap<number, string>;
    expandTools?: ToolExpansionMap;
};

export function retainHistorianInputWindow(
    chunk: SessionChunk,
    summaries: readonly SummaryRange[],
    expandTools?: ToolExpansionMap,
): HistorianInputWindow {
    const expected = new Map<number, string>();
    for (const { startMessage, endMessage } of summaries) {
        for (let ordinal = startMessage; ordinal <= endMessage; ordinal++) {
            expected.set(ordinal, chunk.inputDigests?.get(ordinal) ?? "");
        }
    }
    return { start: chunk.startIndex, end: chunk.endIndex, expected, expandTools };
}

export function matchesHistorianInputWindow(
    readRange: ReadHistorianInputRange,
    { start, end, expected, expandTools }: HistorianInputWindow,
): boolean {
    return matchesRenderedHistorianInput(readRange, start, end, expected, expandTools);
}

export async function matchesHistorianInputWindows(
    readRange: ReadHistorianInputRange,
    windows: readonly HistorianInputWindow[],
): Promise<boolean> {
    for (const [index, window] of windows.entries()) {
        if (index > 0) await new Promise<void>((resolve) => setImmediate(resolve));
        if (!matchesHistorianInputWindow(readRange, window)) return false;
    }
    return true;
}

type StagedInput = MessageInputDigests | HistorianInputWindow[];
const stagedInputDigests = new WeakMap<
    Database,
    Map<string, { lastRowId: number; input: StagedInput }>
>();

function lastStagingRowId(db: Database, sessionId: string): number | undefined {
    return db
        .prepare<[string], { id: number }>(
            "SELECT id FROM recomp_compartments WHERE session_id = ? ORDER BY sequence DESC LIMIT 1",
        )
        .get(sessionId)?.id;
}

function loadStagedInput(db: Database, sessionId: string): StagedInput | undefined {
    const previous = stagedInputDigests.get(db)?.get(sessionId);
    // Digests do not survive a restart. Summaries from a different process use
    // the same endpoint and coverage checks as before.
    if (previous && previous.lastRowId === lastStagingRowId(db, sessionId)) return previous.input;
    forgetStagedHistorianInput(db, sessionId);
}

export function loadStagedHistorianInput(db: Database, sessionId: string): MessageInputDigests {
    const input = loadStagedInput(db, sessionId);
    return input instanceof Map ? input : new Map();
}

export function loadStagedHistorianInputWindows(
    db: Database,
    sessionId: string,
): HistorianInputWindow[] {
    const input = loadStagedInput(db, sessionId);
    return Array.isArray(input) ? input : [];
}

export function rememberStagedHistorianInput(
    db: Database,
    sessionId: string,
    input: StagedInput,
): void {
    const lastRowId = lastStagingRowId(db, sessionId);
    if (lastRowId === undefined) return;
    let sessions = stagedInputDigests.get(db);
    if (!sessions) {
        sessions = new Map();
        stagedInputDigests.set(db, sessions);
    }
    sessions.set(sessionId, { lastRowId, input });
}

export function forgetStagedHistorianInput(db: Database, sessionId: string): void {
    stagedInputDigests.get(db)?.delete(sessionId);
}

export const HISTORIAN_INPUT_CHANGED = "Raw history changed while the historian was running.";

type AttemptKind = "incremental" | "recomp";
const staleInputCounts = new WeakMap<Database, Map<string, number>>();

export function beginHistorianInputAttempt(db: Database, sessionId: string, kind: AttemptKind) {
    let counts = staleInputCounts.get(db);
    if (!counts) {
        counts = new Map();
        staleInputCounts.set(db, counts);
    }
    const key = `${kind}:${sessionId}`;
    const consecutive = (counts.get(key) ?? 0) + 1;
    counts.delete(key);
    return () => {
        counts.set(key, consecutive);
        return consecutive >= 3;
    };
}

export function discardStaleRecompInput(
    db: Database,
    sessionId: string,
    leaseHolderId: string,
    countMismatch: () => boolean,
): string {
    return db
        .transaction(() => {
            if (!isCompartmentLeaseHeld(db, sessionId, leaseHolderId)) {
                return "## Magic Recomp — Skipped\n\nThe rebuild no longer holds its publication lease. No history was replaced.";
            }
            clearRecompStaging(db, sessionId);
            forgetStagedHistorianInput(db, sessionId);
            const failed = countMismatch();
            if (failed) incrementHistorianFailure(db, sessionId, HISTORIAN_INPUT_CHANGED);
            return `## Magic Recomp — ${failed ? "Failed" : "Deferred"}\n\n${HISTORIAN_INPUT_CHANGED} Your current history is unchanged. Run /ctx-recomp again to read the current messages.`;
        })
        .immediate();
}
