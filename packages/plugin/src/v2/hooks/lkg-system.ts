import { createHash } from "node:crypto";
import type { LkgSlot } from "../../hooks/magic-context/lkg-slot";
import {
    clonePreservingInstances,
    clonePreservingInstancesMeasured,
    containsHostInstance,
} from "./payload";
import type { SessionContext, V2Message } from "./types";

type System = SessionContext["system"];

const DEFAULT_LIMITS: V2LkgSystemReplayLimits = {
    maxEntries: 1000,
    totalMaxBytes: 32 * 1024 * 1024,
};

const SESSION_ENTRY_BYTES = 512;

export interface V2LkgSystemReplayLimits {
    maxEntries: number;
    totalMaxBytes: number;
}

// Match the host's serialized request, not the identity of its freshly built
// messages. JSON also escapes lone surrogates before conversion to UTF-8.
function requestDigest(value: unknown): string {
    return createHash("sha256").update(JSON.stringify(value)).digest("hex");
}

function identity(slot: LkgSlot): string {
    return createHash("sha256")
        .update(
            JSON.stringify({
                capturedAt: slot.capturedAt,
                captureSequence: slot.captureSequence,
                rowVersion: slot.rowVersion,
                modelKey: slot.modelKey,
                providerKey: slot.providerKey,
                inputIdSeq: slot.inputIdSeq,
                inputContentDigests: slot.inputContentDigests,
            }),
        )
        .update(slot.jsonPrefix)
        .digest("hex");
}

/**
 * The host checkpoint message a request was served with after a host fold, and
 * the summary text that the head message's baseline replaced inside it. A
 * replay puts the same checkpoint in front of the saved messages, so the
 * request starts with the bytes the saved request started with.
 */
export interface V2LkgCheckpointHead {
    checkpoint: V2Message;
    submitted: string;
    /** The history head recorded for a checkpoint that stores the note in
     * place of its head; absent when the stored text is the head itself. */
    head?: string;
}

/**
 * What the host handed the pass besides the messages the saved copy binds by
 * id and digest: its own system prompt and, after a host fold, its checkpoint
 * message (which the restore takes out of the messages, so no message digest
 * covers it).
 */
export interface V2LkgHostInput {
    system: System;
    checkpoint: V2Message | null;
}

interface SharedSystem {
    served: System;
    bytes: number;
    refs: number;
}

interface SessionReplayEntry {
    slot: string;
    inputDigest: string;
    servedDigest: string;
    head: V2LkgCheckpointHead | null;
    bytes: number;
}

/**
 * A message snapshot may replay only with the system and checkpoint head that
 * were served alongside it, and only when the host sent the same system prompt
 * and checkpoint message it sent then.
 *
 * Identical served systems are stored once and shared by reference; the cache
 * is bounded by both entry count and estimated heap bytes.
 */
export class V2LkgSystemReplay {
    private readonly limits: Readonly<V2LkgSystemReplayLimits>;
    /** Session entries in least-recently-used order. */
    private readonly sessions = new Map<string, SessionReplayEntry>();
    /** Content-addressed served systems, kept alive by session references. */
    private readonly served = new Map<string, SharedSystem>();
    private totalBytes = 0;
    private nextPrivateServedKey = 1;

    constructor(limits: V2LkgSystemReplayLimits = DEFAULT_LIMITS) {
        if (!Number.isSafeInteger(limits.maxEntries) || limits.maxEntries < 1)
            throw new Error(`V2LkgSystemReplay: maxEntries must be >= 1, got ${limits.maxEntries}`);
        if (!Number.isSafeInteger(limits.totalMaxBytes) || limits.totalMaxBytes < 1)
            throw new Error(
                `V2LkgSystemReplay: totalMaxBytes must be >= 1, got ${limits.totalMaxBytes}`,
            );
        this.limits = { ...limits };
    }

    capture(
        sessionId: string,
        slot: LkgSlot,
        input: V2LkgHostInput,
        served: System,
        head: V2LkgCheckpointHead | null,
    ): void {
        // Drop the previous entry first: a capture that cannot be kept must
        // leave a replay miss, not the older request.
        this.removeSession(sessionId);
        const slotDigest = identity(slot);
        const inputDigest = hostInputDigest(input);
        const servedDigest = containsHostInstance(served)
            ? `private:${this.nextPrivateServedKey++}`
            : requestDigest(served);
        const headClone = head ? clonePreservingInstancesMeasured(head) : undefined;
        const entryBytes = (headClone?.bytes ?? 0) + SESSION_ENTRY_BYTES;
        let shared = this.served.get(servedDigest);
        if (shared) {
            if (entryBytes + shared.bytes > this.limits.totalMaxBytes) return;
        } else {
            const servedClone = clonePreservingInstancesMeasured(served);
            if (entryBytes + servedClone.bytes > this.limits.totalMaxBytes) return;
            shared = { served: servedClone.copy, bytes: servedClone.bytes, refs: 0 };
            this.served.set(servedDigest, shared);
            this.totalBytes += shared.bytes;
        }
        shared.refs += 1;
        const entry: SessionReplayEntry = {
            slot: slotDigest,
            inputDigest,
            servedDigest,
            head: headClone?.copy ?? null,
            bytes: entryBytes,
        };
        this.sessions.set(sessionId, entry);
        this.totalBytes += entryBytes;
        for (const oldest of this.sessions.keys()) {
            if (
                this.sessions.size <= this.limits.maxEntries &&
                this.totalBytes <= this.limits.totalMaxBytes
            )
                break;
            this.removeSession(oldest);
        }
    }

    /**
     * Put the served system into `target` and return the checkpoint head to
     * apply (null when the saved request had none), or undefined when the saved
     * copy may not replay for this input.
     */
    restore(
        sessionId: string,
        slot: LkgSlot | undefined,
        input: V2LkgHostInput,
        target: System,
    ): { head: V2LkgCheckpointHead | null } | undefined {
        const saved = this.sessions.get(sessionId);
        if (!saved) return undefined;
        if (!slot) {
            this.removeSession(sessionId);
            return undefined;
        }
        // Slot reads return copies. Match their content identity, not object identity.
        // After restart, the system served with the snapshot is unknown. A
        // successful transform must capture the system and messages together again.
        if (saved.slot !== identity(slot) || saved.inputDigest !== hostInputDigest(input))
            return undefined;
        const shared = this.served.get(saved.servedDigest);
        if (!shared) {
            this.removeSession(sessionId);
            return undefined;
        }
        this.touch(sessionId, saved);
        target.splice(0, target.length, ...clonePreservingInstances(shared.served));
        return { head: saved.head ? clonePreservingInstances(saved.head) : null };
    }

    forget(sessionId: string): void {
        this.removeSession(sessionId);
    }

    /** Kept sessions and estimated bytes for the debug memory report. Per-session bytes include
     * referenced shared systems, so they can sum above totalBytes. */
    stats(): {
        entries: number;
        servedEntries: number;
        totalBytes: number;
        sessions: Array<{ sessionId: string; bytes: number }>;
    } {
        return {
            entries: this.sessions.size,
            servedEntries: this.served.size,
            totalBytes: this.totalBytes,
            sessions: [...this.sessions].map(([sessionId, entry]) => ({
                sessionId,
                bytes: entry.bytes + (this.served.get(entry.servedDigest)?.bytes ?? 0),
            })),
        };
    }

    private removeSession(sessionId: string): void {
        const entry = this.sessions.get(sessionId);
        if (!entry) return;
        this.sessions.delete(sessionId);
        this.totalBytes -= entry.bytes;
        const shared = this.served.get(entry.servedDigest);
        if (!shared) return;
        shared.refs -= 1;
        if (shared.refs > 0) return;
        this.served.delete(entry.servedDigest);
        this.totalBytes -= shared.bytes;
    }

    private touch(sessionId: string, entry: SessionReplayEntry): void {
        this.sessions.delete(sessionId);
        this.sessions.set(sessionId, entry);
    }
}

function hostInputDigest(input: V2LkgHostInput): string {
    return requestDigest({ system: input.system, checkpoint: input.checkpoint });
}
