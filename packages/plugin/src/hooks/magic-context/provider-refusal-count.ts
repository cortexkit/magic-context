import { AsyncLocalStorage } from "node:async_hooks";
import { createHash } from "node:crypto";
import { BoundedSessionMap } from "../../shared/bounded-session-map";

export { isProviderSizeRefusal } from "../../features/magic-context/overflow-detection";

export interface ProviderRefusalPass {
    take(model: string | undefined): number | undefined;
    save(model: string | undefined, tokens: number | undefined): void;
    freeze(model: string, measure: () => number | undefined): void;
    observeHistory(history: RefusalHistorySnapshot): void;
}

/**
 * The host's raw input history of one pass, before the transform touches it.
 * `values` holds, message after message, the role and then each part's kind
 * and content; `ends[i]` is the index in `values` just past message `i`.
 * Strings and objects are held by reference: taking a snapshot copies no text
 * and serializes nothing, so an ordinary pass pays only for the references.
 */
export interface RefusalHistorySnapshot {
    readonly values: readonly unknown[];
    readonly ends: readonly number[];
}

type Count = { model: string; tokens: number };
const RUN_END_GRACE_MS = 5_000;

type RequestCount = {
    pass: ProviderRefusalPass;
    prepared?: Count | { model: string; measure: () => number | undefined };
    refused?: Count;
    startedAt?: number;
    priorAssistantMessageID?: string;
    ambiguousOutcome?: true;
    /** This pass's raw input, kept until its request's outcome is known. */
    snapshot?: RefusalHistorySnapshot;
    /** One digest per message of a refused request, made when the refusal armed. */
    digests?: readonly string[];
    runEndTimer?: ReturnType<typeof setTimeout>;
    settled?: true;
};

/** Host-local evidence of a provider refusal. A saved recovery flag is not a new refusal. */
export class ProviderRefusalCounts {
    private readonly requests = new BoundedSessionMap<RequestCount>(1000);

    begin(
        session: string,
        startedAt?: number,
        priorAssistantMessageID?: string,
    ): ProviderRefusalPass {
        const previous = this.requests.get(session);
        let pending = previous?.refused;
        let refusedDigests = pending === undefined ? undefined : previous?.digests;
        if (previous) this.settle(session);
        // A count belongs to the content of the request it measured. Until this
        // pass shows that request again as the start of its own history, the
        // count is not evidence about it.
        let historyMatches = false;
        const request: RequestCount = {
            startedAt,
            priorAssistantMessageID,
            pass: {
                take: (model) => {
                    const count = pending;
                    pending = undefined;
                    return this.requests.get(session) === request &&
                        historyMatches &&
                        count?.model === model
                        ? count?.tokens
                        : undefined;
                },
                save: (model, tokens) => {
                    if (this.requests.get(session) !== request || request.ambiguousOutcome) return;
                    request.prepared = makeCount(model, tokens);
                },
                freeze: (model, measure) => {
                    if (
                        this.requests.get(session) === request &&
                        !request.ambiguousOutcome &&
                        !request.settled
                    )
                        request.prepared = { model, measure };
                },
                observeHistory: (history) => {
                    if (request.settled) return;
                    request.snapshot = history;
                    if (pending !== undefined) {
                        // Messages may be appended after the refused request (the user
                        // sent again), but an edit, removal or reorder of any of its
                        // messages makes the count describe a different request.
                        historyMatches =
                            refusedDigests !== undefined &&
                            startsWithDigests(history, refusedDigests);
                        if (!historyMatches) pending = undefined;
                    }
                    refusedDigests = undefined;
                },
            },
        };
        // Even if this pass fails locally, a later pass cannot reuse the refusal.
        this.requests.set(session, request);
        return request.pass;
    }

    latest(session: string, replyStartedAt?: number): ProviderRefusalPass | undefined {
        const request = this.requests.get(session);
        if (request?.ambiguousOutcome) return;
        if (
            replyStartedAt !== undefined &&
            (!Number.isFinite(replyStartedAt) ||
                (request?.startedAt !== undefined && replyStartedAt < request.startedAt))
        )
            return undefined;
        return request?.pass;
    }

    latestForTerminalFailure(
        session: string,
        assistantMessageID: string | undefined,
    ): ProviderRefusalPass | undefined {
        const request = this.requests.get(session);
        // An assistant row already present at preparation cannot be the reply
        // to the draft being prepared, even if its error notification arrives now.
        if (
            assistantMessageID !== undefined &&
            assistantMessageID === request?.priorAssistantMessageID
        )
            return undefined;
        return this.latest(session);
    }

    forget(session: string): void {
        this.settle(session);
        this.requests.delete(session);
    }

    /**
     * Whether the session still holds its latest pass's raw history. It should
     * only until its outcome or the end of the run-end grace period.
     */
    retainsHistorySnapshot(session: string): boolean {
        return this.requests.get(session)?.snapshot !== undefined;
    }

    /** Whether the session still holds its latest pass's frozen request for a later count. */
    retainsFrozenDraft(session: string): boolean {
        const prepared = this.requests.get(session)?.prepared;
        return prepared !== undefined && "measure" in prepared;
    }

    /** A host can announce the end of a run before delivering the failed reply. */
    endRun(session: string, releaseTransport?: () => void): void {
        const request = this.requests.get(session);
        if (!request || request.settled || request.runEndTimer) return;
        const timer = setTimeout(() => {
            if (this.requests.peek(session)?.runEndTimer === timer) this.settle(session);
            releaseTransport?.();
        }, RUN_END_GRACE_MS);
        timer.unref();
        request.runEndTimer = timer;
    }

    /** Release the request, but keep any armed count and its digests for the next pass. */
    protected settle(session: string): void {
        const request = this.requests.get(session);
        if (!request) return;
        clearTimeout(request.runEndTimer);
        request.runEndTimer = undefined;
        request.settled = true;
        request.prepared = undefined;
        request.snapshot = undefined;
    }

    /** A side request can report an outcome on the same session as the main request. */
    markOutcomeAmbiguous(session: string): void {
        const request = this.requests.get(session);
        if (!request) return;
        request.ambiguousOutcome = true;
        request.prepared = undefined;
        request.snapshot = undefined;
    }

    /**
     * A size refusal whose own wire request will be counted instead. The pass's
     * history snapshot stays, so the exact count can arm if it arrives in time.
     */
    discardDraft(session: string, pass: ProviderRefusalPass): void {
        const request = this.requests.get(session);
        if (request?.pass !== pass) return;
        request.prepared = undefined;
        request.refused = undefined;
    }

    /** The request ended without a size refusal; nothing of it can be counted. */
    discardPreparation(session: string, pass: ProviderRefusalPass): void {
        const request = this.requests.get(session);
        if (request?.pass !== pass) return;
        request.prepared = undefined;
        request.snapshot = undefined;
    }

    refusal(session: string, model?: string, pass?: ProviderRefusalPass, tokens?: number): void {
        const request = this.requests.get(session);
        if (
            !request ||
            request.settled ||
            request.ambiguousOutcome ||
            (pass !== undefined && request.pass !== pass)
        )
            return;
        const exact = pass && makeCount(model, tokens);
        if (exact) {
            request.refused = exact;
            armHistory(request);
            return;
        }
        if (request.refused || (model !== undefined && request.prepared?.model !== model)) return;
        const prepared = request.prepared;
        if (prepared && "measure" in prepared) {
            // Release the saved bytes even if an opaque row makes counting impossible.
            request.prepared = undefined;
            try {
                request.refused = makeCount(prepared.model, prepared.measure());
            } catch {
                // Incomplete data falls back to the planner's usual reading.
            }
        } else request.refused = prepared;
        armHistory(request);
    }
}

function makeCount(model: string | undefined, tokens: number | undefined): Count | undefined {
    return model && tokens !== undefined && Number.isFinite(tokens) && tokens > 0
        ? { model, tokens }
        : undefined;
}

/**
 * Digest the refused request's messages once, when its count arms, and let the
 * raw snapshot go. Without a snapshot there is nothing to compare a later pass
 * with, so the count can never be used.
 */
function armHistory(request: RequestCount): void {
    if (!request.refused) return;
    const snapshot = request.snapshot;
    request.snapshot = undefined;
    if (request.digests || !snapshot) return;
    try {
        const digests: string[] = [];
        for (let index = 0; index < snapshot.ends.length; index++)
            digests.push(digestMessage(snapshot, index));
        request.digests = digests;
    } catch {
        // A value that cannot be serialized leaves the count unusable.
    }
}

/**
 * The only place a history snapshot is serialized and hashed. Kept as an
 * object so tests can count its calls: an ordinary pass must make none.
 */
export const refusalHistoryDigest = {
    serialize: (values: readonly unknown[]): string => JSON.stringify(values),
    hash: (text: string): string => createHash("sha256").update(text).digest("base64"),
};

function digestMessage(history: RefusalHistorySnapshot, index: number): string {
    const start = index === 0 ? 0 : history.ends[index - 1]!;
    return refusalHistoryDigest.hash(
        refusalHistoryDigest.serialize(history.values.slice(start, history.ends[index])),
    );
}

/** True when the refused messages open `history` unchanged, in order. Stops at the first difference. */
function startsWithDigests(history: RefusalHistorySnapshot, digests: readonly string[]): boolean {
    if (history.ends.length < digests.length) return false;
    try {
        for (let index = 0; index < digests.length; index++)
            if (digestMessage(history, index) !== digests[index]) return false;
    } catch {
        return false;
    }
    return true;
}

/**
 * Take a pass's snapshot. `read` pushes one message's role and its parts' kinds
 * and contents onto `values`, by reference.
 */
export function snapshotRefusalHistory<T>(
    rows: readonly T[],
    read: (row: T, values: unknown[]) => void,
): RefusalHistorySnapshot {
    const values: unknown[] = [];
    const ends = new Array<number>(rows.length);
    for (let index = 0; index < rows.length; index++) {
        read(rows[index]!, values);
        ends[index] = values.length;
    }
    return { values, ends };
}

/**
 * Every own field of a part kind (or message kind) that has no dedicated reader,
 * name and value by reference. Such kinds are rare and the transform does not
 * rewrite them. A field the host changes between passes discards the count,
 * and the planner then works from the provider's last usage reading alone, as
 * it does when no refusal happened.
 */
export function pushRefusalFields(
    record: Record<string, unknown>,
    values: unknown[],
    skip?: string,
): void {
    for (const key in record) {
        if (key !== skip) values.push(key, record[key]);
    }
}

/**
 * One OpenCode message, `{ info, parts }`, as the OpenCode 1 host hands it over.
 * Text is held as the string the host gave; the transform later writes tags and
 * placeholders into these same part objects, which this copy never sees. A tool's
 * input object is held by reference: no transform code mutates it in place (drops
 * replace the whole input on a cloned part).
 */
export function readOpenCodeRefusalMessage(
    message: { info: { role?: unknown }; parts: readonly unknown[] },
    values: unknown[],
): void {
    values.push(message.info.role);
    for (const part of message.parts) {
        if (part === null || typeof part !== "object") {
            values.push(part);
            continue;
        }
        const record = part as Record<string, unknown>;
        switch (record.type) {
            case "text":
            case "reasoning":
                values.push(record.type, record.text);
                break;
            case "tool": {
                const state = (record.state ?? {}) as Record<string, unknown>;
                values.push(
                    "tool",
                    record.tool,
                    state.status,
                    state.input,
                    state.output,
                    state.error,
                    state.attachments,
                );
                break;
            }
            case "file":
                // The url and type, never the bytes behind them on an ordinary pass.
                values.push("file", record.mime, record.url, record.filename);
                break;
            default:
                pushRefusalFields(record, values);
        }
    }
}

const activePass = new AsyncLocalStorage<{
    session: string;
    pass: ProviderRefusalPass;
}>();

export function withProviderRefusalPass<T>(
    session: string,
    pass: ProviderRefusalPass,
    run: () => T,
): T {
    return activePass.run({ session, pass }, run);
}

export function takeProviderRefusedInputTokens(
    session: string,
    model: string | undefined,
): number | undefined {
    const active = activePass.getStore();
    if (active?.session !== session) return undefined;
    return active.pass.take(model);
}
