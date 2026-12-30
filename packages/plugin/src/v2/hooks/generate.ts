import { sessionLog } from "../../shared/logger";
import { inRootAsyncContext } from "../../shared/sqlite";
import {
    digestHostPrefix,
    type HostPrefixRecord,
    recordHostPrefix,
} from "./generate-anchor-record";
import { clonePreservingInstances, clonePreservingInstancesMeasured } from "./payload";
import type { SessionContext, V2Message } from "./types";

class GenerateReplayAnchor {
    private digest?: Promise<string | undefined>;
    onRelease?: () => void;

    constructor(
        readonly id: string,
        readonly tailCount: number,
        private record: HostPrefixRecord | undefined,
    ) {}

    get recordBytes(): number {
        return this.record?.bytes ?? 0;
    }

    get prefixDigest(): Promise<string | undefined> {
        return (this.digest ??= digestHostPrefix(() => this.record).finally(() => this.release()));
    }

    release(): void {
        this.record = undefined;
        const release = this.onRelease;
        this.onRelease = undefined;
        release?.();
    }
}

/** Preserve the host boundary before Magic Context tags or drops tool results. */
export function generateReplayAnchor(messages: V2Message[]): GenerateReplayAnchor | undefined {
    let index = messages.length - 1;
    while (index >= 0 && !messages[index]?.id) index--;
    if (index < 0) return undefined;
    const id = messages.at(index)?.id;
    if (!id) return undefined;
    return new GenerateReplayAnchor(
        id,
        messages.length - index - 1,
        recordHostPrefix(messages, messages.length),
    );
}

interface ServedPrefix {
    anchor: GenerateReplayAnchor;
    model: string;
    agent: string;
    system: SessionContext["system"];
    messages: V2Message[];
    tools: SessionContext["tools"];
    /** Estimated heap this copy keeps alive; see {@link clonePreservingInstancesMeasured}. */
    bytes: number;
}

export interface GenerateReplayLimits {
    /** Most sessions kept; the least recently captured or replayed one goes first. */
    maxSessions: number;
    /** A session whose served request is estimated above this is not kept at all. */
    sessionMaxBytes: number;
    /** Ceiling on the estimate summed over every kept session. */
    totalMaxBytes: number;
    /** Ceiling on lazy host records. One larger input can be hashing outside this budget. */
    maxRecordBytes?: number;
}

/**
 * Each kept session holds a copy of its whole served request. Measured on a synthetic
 * 6,000-message session with about 10 MB of text, the estimate is about 21 MiB and the
 * heap actually kept about 12 MiB (the runtime stores most text one byte per character).
 * The per-session cap fits sessions several times that size, and the total fits two
 * sessions at the cap or around ten sessions of that measured size, so a few long
 * sessions in use together do not evict each other on every turn. The figures match the
 * shared last-good-request entry cache (`LKG_ENTRY_CACHE_*`).
 */
export const DEFAULT_GENERATE_REPLAY_LIMITS: Readonly<GenerateReplayLimits> = Object.freeze({
    maxSessions: 16,
    sessionMaxBytes: 128 * 1024 * 1024,
    totalMaxBytes: 256 * 1024 * 1024,
});

class AnchorRecordBudget {
    private readonly records = new Map<GenerateReplayAnchor, () => void>();
    private bytes = 0;
    private inFlight?: () => void;

    constructor(readonly limit: number) {}

    add(anchor: GenerateReplayAnchor, evict: () => void): void {
        const bytes = anchor.recordBytes;
        if (bytes === 0) return;
        if (bytes > this.limit) {
            // A large raw history can have a tiny served copy. Don't put it in
            // the lazy cache or evict the other sessions to make room. Process
            // one such input at a time across all hooks, without a wait queue.
            // Replacement cancels the old digest at its next slice boundary.
            this.inFlight?.();
            this.inFlight = evict;
            // Don't retain the main pass's inputs through its async context.
            // An earlier side question starts the same memoized digest.
            const timer = inRootAsyncContext(() =>
                setTimeout(() => {
                    void anchor.prefixDigest.catch(evict);
                }, 0),
            );
            anchor.onRelease = () => {
                clearTimeout(timer);
                this.inFlight = undefined;
            };
            return;
        }
        while (this.bytes + bytes > this.limit) {
            const oldest = this.records.values().next().value;
            if (!oldest) throw new Error("Replay record budget has no entry to evict");
            oldest();
        }
        this.records.set(anchor, evict);
        this.bytes += bytes;
        anchor.onRelease = () => {
            this.records.delete(anchor);
            this.bytes -= bytes;
        };
    }
}

const recordBudgets = new WeakMap<Readonly<GenerateReplayLimits>, AnchorRecordBudget>();

/** OpenCode's /btw requests reuse the last main request's system and history.
 * They never run the turn transform, which executes drops and advances counters.
 *
 * Kept requests are bounded by {@link GenerateReplayLimits}. A session without a kept
 * request (evicted, over the per-session cap, or never captured since the process
 * started) gets no replay: `apply` leaves the host's request exactly as the host built
 * it, the same as on a cold start, rather than reusing an older served request. */
export class V2GenerateReplay {
    /** In least-recently-used order: the first entry is evicted first. */
    private readonly prefixes = new Map<string, ServedPrefix>();
    private totalBytes = 0;
    private readonly limits: Readonly<GenerateReplayLimits>;
    private readonly records: AnchorRecordBudget;
    private disposed = false;

    constructor(limits: GenerateReplayLimits = DEFAULT_GENERATE_REPLAY_LIMITS) {
        if (
            !Number.isSafeInteger(limits.maxSessions) ||
            limits.maxSessions < 1 ||
            !Number.isSafeInteger(limits.sessionMaxBytes) ||
            limits.sessionMaxBytes < 1 ||
            !Number.isSafeInteger(limits.totalMaxBytes) ||
            limits.totalMaxBytes < 1
        )
            throw new Error("Generate replay limits must be positive integers");
        this.limits = { ...limits };
        const recordLimit =
            limits.maxRecordBytes ?? Math.min(128 * 1024 * 1024, limits.totalMaxBytes);
        if (!Number.isSafeInteger(recordLimit) || recordLimit < 1)
            throw new Error("Generate replay record limit must be a positive integer");
        let records = recordBudgets.get(limits);
        if (!records) recordBudgets.set(limits, (records = new AnchorRecordBudget(recordLimit)));
        this.records = records;
    }

    capture(draft: SessionContext, anchor: GenerateReplayAnchor | undefined): void {
        if (this.disposed) {
            anchor?.release();
            return;
        }
        const sessionID = draft.sessionID;
        // Drop the previous request first: if this one is not kept, a later replay
        // must find nothing rather than the older request.
        this.forget(sessionID);
        if (!anchor) {
            sessionLog(draft.sessionID, "generate replay capture skipped: no-anchor");
            return;
        }
        const parts = {
            system: clonePreservingInstancesMeasured(draft.system),
            messages: clonePreservingInstancesMeasured(draft.messages),
            tools: clonePreservingInstancesMeasured(draft.tools),
        };
        // The record has its own limit. Charge only the anchor ID and digest here.
        const anchorBytes = 32 + 3 * 16 + 2 * anchor.id.length + 2 * 64 + 8;
        const bytes =
            256 + anchorBytes + parts.system.bytes + parts.messages.bytes + parts.tools.bytes;
        if (bytes > this.limits.sessionMaxBytes || bytes > this.limits.totalMaxBytes) {
            anchor.release();
            sessionLog(
                draft.sessionID,
                `generate replay capture skipped: over-session-cap (${bytes} > ${Math.min(this.limits.sessionMaxBytes, this.limits.totalMaxBytes)} bytes)`,
            );
            return;
        }
        while (
            this.prefixes.size > 0 &&
            (this.prefixes.size >= this.limits.maxSessions ||
                this.totalBytes + bytes > this.limits.totalMaxBytes)
        ) {
            const oldest = this.prefixes.keys().next().value;
            if (oldest === undefined) break;
            this.forget(oldest);
        }
        this.prefixes.set(sessionID, {
            anchor,
            model: `${draft.model.providerID}/${draft.model.id}`,
            agent: draft.agent,
            system: parts.system.copy,
            messages: parts.messages.copy,
            tools: parts.tools.copy,
            bytes,
        });
        this.totalBytes += bytes;
        this.records.add(anchor, () => {
            if (this.prefixes.get(sessionID)?.anchor === anchor) this.forget(sessionID);
        });
    }

    forget(sessionID: string): void {
        const prefix = this.prefixes.get(sessionID);
        if (!prefix) return;
        this.prefixes.delete(sessionID);
        this.totalBytes -= prefix.bytes;
        prefix.anchor.release();
    }

    dispose(): void {
        this.disposed = true;
        for (const sessionID of this.prefixes.keys()) this.forget(sessionID);
    }

    /** Kept sessions and their estimated bytes, for debug memory diagnostics. */
    stats(): { totalBytes: number; sessions: Array<{ sessionId: string; bytes: number }> } {
        return {
            totalBytes: this.totalBytes,
            sessions: [...this.prefixes].map(([sessionId, prefix]) => ({
                sessionId,
                bytes: prefix.bytes,
            })),
        };
    }

    async apply(draft: SessionContext): Promise<boolean> {
        const prefix = this.prefixes.get(draft.sessionID);
        const skip = (reason: string): false => {
            sessionLog(draft.sessionID, `generate replay apply skipped: ${reason}`);
            return false;
        };
        if (!prefix) return skip("no-prefix");
        // A replayed session is in use again; keep it over idle sessions.
        this.prefixes.delete(draft.sessionID);
        this.prefixes.set(draft.sessionID, prefix);
        if (prefix.model !== `${draft.model.providerID}/${draft.model.id}`)
            return skip("model-mismatch");
        if (prefix.agent !== draft.agent) return skip("agent-mismatch");
        // Host checkpoints can remove the anchor. Without it we cannot distinguish
        // already-served history from the live tail, so leave the request alone.
        const index = draft.messages.findIndex((message) => message.id === prefix.anchor.id);
        if (index < 0) return skip("anchor-not-found");
        const end = index + 1 + prefix.anchor.tailCount;
        // Count alone can consume a new side question after a checkpoint removed
        // tool results. Match the original host tail, not its managed replacement.
        if (draft.messages.length < end) return skip("anchor-tail-mismatch");
        // Edit and revert events also discard the saved prefix, but a generate
        // request can race a late event or follow an edit whose event never reached us.
        const input = recordHostPrefix(draft.messages, end);
        const digest = await prefix.anchor.prefixDigest;
        if (digest === undefined || this.prefixes.get(draft.sessionID) !== prefix)
            return skip("no-prefix");
        const observed = await digestHostPrefix(() =>
            this.prefixes.get(draft.sessionID) === prefix ? input : undefined,
        );
        // Another main turn, edit, or undo can invalidate the prefix while hashing yields.
        if (this.prefixes.get(draft.sessionID) !== prefix) return skip("no-prefix");
        if (observed !== digest) return skip("history-mismatch");
        const tail = draft.messages.slice(end);
        draft.messages.splice(
            0,
            draft.messages.length,
            ...clonePreservingInstances(prefix.messages),
            ...tail,
        );
        draft.system.splice(0, draft.system.length, ...clonePreservingInstances(prefix.system));
        // Tool definitions precede history in some provider cache keys. Reuse the
        // descriptions served by the main hook rather than the host's raw tools.
        draft.tools = clonePreservingInstances(prefix.tools);
        return true;
    }
}
