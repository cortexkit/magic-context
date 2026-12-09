import { isCompartmentLeaseHeld } from "../../features/magic-context/compartment-lease";
import {
    clearRecompStaging,
    markRecompStagingKept,
} from "../../features/magic-context/compartment-storage";
import { incrementHistorianFailure } from "../../features/magic-context/storage";
import type { ToolExpansionMap } from "../../shared/historian-tool-template";
import type { Database } from "../../shared/sqlite";
import {
    digestHistorianInputMessage,
    matchesRenderedHistorianInput,
    RAW_SESSION_TAG_KEY_PAGE_SIZE,
    type ReadHistorianInputRange,
    type SessionChunk,
    visitRawSessionMessagesAsync,
} from "./read-session-chunk";
import type { RawMessage } from "./read-session-raw";

export type MessageInputDigests = Map<number, { digest: string; expandTools?: ToolExpansionMap }>;
type SummaryRange = { startMessage: number; endMessage: number };

export function retainHistorianInputDigests(
    target: MessageInputDigests,
    chunk: SessionChunk,
    summaries: readonly SummaryRange[],
    expandTools?: ToolExpansionMap,
): boolean {
    let complete = true;
    for (const { startMessage, endMessage } of summaries) {
        for (let ordinal = startMessage; ordinal <= endMessage; ordinal++) {
            const digest = chunk.inputDigests?.get(ordinal);
            if (digest !== undefined) target.set(ordinal, { digest, expandTools });
            else complete = false;
        }
    }
    return complete;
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
    const firstMismatch = (): number | undefined => {
        let first: number | undefined;
        for (const ordinal of remaining.keys()) {
            if (first === undefined || ordinal < first) first = ordinal;
        }
        return first;
    };
    return { observe, matches: () => remaining.size === 0, firstMismatch };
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

export async function firstMismatchedHistorianInputWindow(
    readRange: ReadHistorianInputRange,
    windows: readonly HistorianInputWindow[],
): Promise<number> {
    for (const [index, window] of windows.entries()) {
        if (index > 0) await new Promise<void>((resolve) => setImmediate(resolve));
        if (!matchesHistorianInputWindow(readRange, window)) return index;
    }
    return -1;
}

type StagedPass = {
    number: number;
    firstSequence: number;
    firstOrdinal: number;
    promptInput: HistorianInputWindow;
    complete: boolean;
};
type StagedInput = {
    digests: MessageInputDigests;
    windows: HistorianInputWindow[] | null;
    passes: StagedPass[];
    keptByCut: boolean;
};
type StagedInputRecord = { lastRowId: number; input: StagedInput };
const stagedInputDigests = new WeakMap<Database, Map<string, StagedInputRecord>>();

function lastStagingRowId(db: Database, sessionId: string): number | undefined {
    return db
        .prepare<[string], { id: number }>(
            "SELECT id FROM recomp_compartments WHERE session_id = ? ORDER BY sequence DESC LIMIT 1",
        )
        .get(sessionId)?.id;
}

export function loadStagedHistorianInput(
    db: Database,
    sessionId: string,
    rendered: boolean,
): StagedInput {
    const previous = stagedInputDigests.get(db)?.get(sessionId);
    // The record of what each prompt read is kept per database connection and
    // is lost on a restart. A rebuild that merely paused resumes without it, on
    // endpoint checks alone, as before. Staged summaries that survived an input
    // change (see markRecompStagingKept) are resumed only with this record;
    // the runners clear them when it is missing.
    if (previous && previous.lastRowId === lastStagingRowId(db, sessionId)) {
        if ((previous.input.windows !== null) === rendered) return previous.input;
    } else {
        forgetStagedHistorianInput(db, sessionId);
    }
    return { digests: new Map(), windows: rendered ? [] : null, passes: [], keptByCut: false };
}

export function retainStagedHistorianPass(
    input: StagedInput,
    number: number,
    chunk: SessionChunk,
    summaries: readonly (SummaryRange & { sequence: number })[],
    expandTools?: ToolExpansionMap,
): void {
    const first = summaries[0];
    if (!first) return;
    const expected = chunk.inputDigests ?? new Map<number, string>();
    let complete: boolean;
    if (input.windows) {
        input.windows.push(retainHistorianInputWindow(chunk, summaries, expandTools));
        complete = expected.size === chunk.endIndex - chunk.startIndex + 1;
    } else {
        complete = retainHistorianInputDigests(input.digests, chunk, summaries, expandTools);
        let next = chunk.startIndex;
        for (const { startMessage, endMessage } of summaries) {
            for (; next < startMessage; next++) if (!expected.has(next)) complete = false;
            next = endMessage + 1;
        }
        for (; next <= chunk.endIndex; next++) if (!expected.has(next)) complete = false;
    }
    // Staging is rewritten each pass, so a row's pass_number records the most
    // recent write, not the pass that produced the summary.
    input.passes.push({
        number,
        firstSequence: first.sequence,
        firstOrdinal: first.startMessage,
        promptInput: { start: chunk.startIndex, end: chunk.endIndex, expected, expandTools },
        complete,
    });
}

export function stagedPassAtMismatch(input: StagedInput, ordinal: number): number {
    // A summary may depend on lookahead beyond its coverage. Start at the
    // earliest prompt that could have included the changed message.
    return input.passes.findIndex((pass) => pass.promptInput.end >= ordinal);
}

export function stagedPassAtWindowMismatch(input: StagedInput, windowIndex: number): number {
    // The window check reports a failed window, not a position. Its first
    // covered message is the earliest position a checked digest can refer to.
    const ordinal = input.passes[windowIndex]?.firstOrdinal;
    return ordinal === undefined ? -1 : stagedPassAtMismatch(input, ordinal);
}

export async function verifyStagedPromptPrefix(
    sessionId: string,
    input: StagedInput,
    failingIndex: number | undefined,
    readRange?: ReadHistorianInputRange,
): Promise<number | undefined> {
    // Re-read everything each prompt contained, lookahead included, in two
    // cases only: a conflict is about to keep the staged summaries in front of
    // the changed message, or this run resumed summaries an earlier conflict
    // kept and is about to publish them. A run with no conflict keeps the
    // released check, which compares only the messages being summarized.
    const count = failingIndex ?? (input.keptByCut ? input.passes.length : 0);
    for (let index = 0; index < count; index++) {
        const prompt = input.passes[index].promptInput;
        if (readRange) {
            if (index > 0) await new Promise<void>((resolve) => setImmediate(resolve));
            if (!matchesHistorianInputWindow(readRange, prompt)) return index;
        } else {
            const remaining = new Map(prompt.expected);
            await visitRawSessionMessagesAsync(
                sessionId,
                prompt.start,
                prompt.end,
                (message) => {
                    if (
                        remaining.get(message.ordinal) ===
                        digestHistorianInputMessage(message, prompt.expandTools)
                    ) {
                        remaining.delete(message.ordinal);
                    }
                    return true;
                },
                {
                    pageSize: RAW_SESSION_TAG_KEY_PAGE_SIZE,
                    yieldBetweenPages: true,
                },
            );
            if (remaining.size > 0) return index;
        }
    }
    return failingIndex;
}

export const RECOMP_INPUT_LEASE_LOST =
    "## Magic Recomp — Skipped\n\nThe rebuild no longer holds its publication lease. No history was replaced.";

export function clearUnverifiedKeptStaging(
    db: Database,
    sessionId: string,
    leaseHolderId: string,
): boolean {
    const cleared = db
        .transaction(() => {
            if (!isCompartmentLeaseHeld(db, sessionId, leaseHolderId)) return false;
            clearRecompStaging(db, sessionId);
            return true;
        })
        .immediate();
    if (cleared) forgetStagedHistorianInput(db, sessionId);
    return cleared;
}

export function withKeptStagingRestartNotice(reply: string): string {
    return `${reply}\n\nThe kept part could not be verified after a restart or reload, so this rebuild started again from the beginning.`;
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
    input: StagedInput,
    failingIndex: number,
): string {
    let kept: { lastRowId: number; failingPass: StagedPass } | undefined;
    let cleared = false;
    const message = db
        .transaction(() => {
            if (!isCompartmentLeaseHeld(db, sessionId, leaseHolderId)) {
                return RECOMP_INPUT_LEASE_LOST;
            }
            const first = input.passes[0];
            const preceding = input.passes[failingIndex - 1];
            const failingPass = input.passes[failingIndex];
            const record = stagedInputDigests.get(db)?.get(sessionId);
            let keptCount = 0;
            // A kept summary must come from a prompt whose messages still
            // match, including the lookahead the model used to choose its boundary.
            if (
                first?.number === 1 &&
                preceding &&
                failingPass &&
                input.passes.slice(0, failingIndex).every((pass) => pass.complete) &&
                record?.input === input &&
                record.lastRowId === lastStagingRowId(db, sessionId)
            ) {
                db.prepare(
                    "DELETE FROM recomp_compartments WHERE session_id = ? AND sequence >= ?",
                ).run(sessionId, failingPass.firstSequence);
                // Facts were overwritten by the discarded passes. No earlier list survives.
                db.prepare("DELETE FROM recomp_facts WHERE session_id = ?").run(sessionId);
                const lastRowId = lastStagingRowId(db, sessionId);
                if (lastRowId !== undefined) {
                    markRecompStagingKept(db, sessionId, preceding.number);
                    kept = { lastRowId, failingPass };
                    keptCount = failingPass.firstSequence - first.firstSequence;
                }
            }
            if (!kept) {
                clearRecompStaging(db, sessionId);
                cleared = true;
            }
            const failed = countMismatch();
            if (failed) incrementHistorianFailure(db, sessionId, HISTORIAN_INPUT_CHANGED);
            const next =
                keptCount > 0
                    ? `Kept ${keptCount} rebuilt ${keptCount === 1 ? "summary" : "summaries"} staged; your current history is unchanged, and running /ctx-recomp again with the same arguments continues from there.`
                    : "Your current history is unchanged. Run /ctx-recomp again to read the current messages.";
            return `## Magic Recomp — ${failed ? "Failed" : "Deferred"}\n\n${HISTORIAN_INPUT_CHANGED} ${next}`;
        })
        .immediate();
    if (kept) {
        const { lastRowId, failingPass } = kept;
        for (const ordinal of input.digests.keys()) {
            if (ordinal >= failingPass.firstOrdinal) input.digests.delete(ordinal);
        }
        input.windows?.splice(failingIndex);
        input.passes.splice(failingIndex);
        input.keptByCut = true;
        stagedInputDigests.get(db)?.set(sessionId, { lastRowId, input });
    } else if (cleared) {
        forgetStagedHistorianInput(db, sessionId);
    }
    return message;
}
