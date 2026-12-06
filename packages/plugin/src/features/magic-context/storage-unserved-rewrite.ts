/**
 * Whether a change to bytes the provider may already have seen was saved
 * without a served main request carrying it yet.
 *
 * On a model whose signed thinking is bound to every byte in front of it, a
 * request must never carry that thinking behind bytes that changed since it
 * was produced. A pass that changes such bytes removes the thinking in the
 * same pass. That only works while the pass that serves the change is the
 * pass that knows about it. Two kinds of save break that link: a command that
 * saves a change outside any pass (/ctx-flush marks queued drops dropped when
 * it runs), and a rebuilding pass that saves a change and is then refused.
 * The next pass replays the saved change as old state and, without this
 * record, keeps the thinking behind it.
 *
 * The record is two counters in the replay document (no schema change):
 *
 * - `rewriteEpoch` goes up, in the same transaction as the save, whenever such
 *   a change is saved (by the command, or by a rebuilding pass before its
 *   first save);
 * - `servedEpoch` is the `rewriteEpoch` value the last served main request
 *   carried.
 *
 * While `rewriteEpoch` is greater and nothing in the process still holds the
 * change back (a live /ctx-flush signal, OpenCode's frozen replay of a refused
 * fold), the next main pass is a rebuild: it has its own ride
 * (`unservedRewrite`), lifts the signed-thinking hold, removes the kept signed
 * thinking and reports the rewrite. Only a served main pass that had rebuild
 * permission sets `servedEpoch`: a refused pass, or one that served old bytes
 * while holding the change back, leaves the debt for a later pass or a
 * restart. A document or counter that cannot be read is neither consulted nor
 * written: the session then behaves as it did before this record existed.
 */
import { sessionLog } from "../../shared/logger";
import type { Database } from "../../shared/sqlite";
import {
    type ReplayDocument,
    ReplayDocumentError,
    readReplayEnvelope,
    updateReplayDocument,
} from "./storage-replay-document";

const REWRITE_EPOCH_KEY = "rewriteEpoch";
const SERVED_EPOCH_KEY = "servedEpoch";

export interface UnservedRewriteState {
    /** The saved-change counter as read; 0 when absent or unreadable. */
    rewriteEpoch: number;
    /** The counter the last served main request carried; 0 when absent or unreadable. */
    servedEpoch: number;
    /** A saved change has not been carried by any served main request. */
    owed: boolean;
    /** False when the document or either counter could not be read (then nothing is owed). */
    readable: boolean;
}

/** A document or counter that cannot be read: nothing owed, nothing to write. */
export const UNREADABLE_UNSERVED_REWRITE: UnservedRewriteState = {
    rewriteEpoch: 0,
    servedEpoch: 0,
    owed: false,
    readable: false,
};

function counter(value: unknown): number | null {
    if (value === undefined) return 0;
    return typeof value === "number" && Number.isSafeInteger(value) && value >= 0 ? value : null;
}

/** The counters held by an already-read replay document. */
export function unservedRewriteFromDocument(doc: ReplayDocument): UnservedRewriteState {
    // A version 1 document is the old flat trailing-blank map: it has no
    // namespaces, so it holds no counters.
    if (doc.version !== 2) return { rewriteEpoch: 0, servedEpoch: 0, owed: false, readable: true };
    const rewriteEpoch = counter(doc[REWRITE_EPOCH_KEY]);
    const servedEpoch = counter(doc[SERVED_EPOCH_KEY]);
    if (rewriteEpoch === null || servedEpoch === null) return UNREADABLE_UNSERVED_REWRITE;
    return { rewriteEpoch, servedEpoch, owed: rewriteEpoch > servedEpoch, readable: true };
}

/**
 * The counters held by a raw `trailing_blank_decisions` value a caller already
 * selected with other columns.
 */
export function unservedRewriteFromRaw(raw: string | null | undefined): UnservedRewriteState {
    if (raw === null || raw === undefined || raw === "")
        return { rewriteEpoch: 0, servedEpoch: 0, owed: false, readable: true };
    let parsed: unknown;
    try {
        parsed = JSON.parse(raw);
    } catch {
        return UNREADABLE_UNSERVED_REWRITE;
    }
    if (typeof parsed !== "object" || parsed === null || Array.isArray(parsed))
        return UNREADABLE_UNSERVED_REWRITE;
    const record = parsed as Record<string, unknown>;
    // The version 1 flat map keys assistants by id, and an assistant id is
    // never a number, so only a version 2 envelope can hold the counters.
    if (record.version !== 2)
        return { rewriteEpoch: 0, servedEpoch: 0, owed: false, readable: true };
    return unservedRewriteFromDocument(record as ReplayDocument);
}

/** Read the counters on their own (callers without a per-pass envelope read). */
export function readUnservedRewrite(db: Database, sessionId: string): UnservedRewriteState {
    try {
        return unservedRewriteFromDocument(readReplayEnvelope(db, sessionId));
    } catch (error) {
        if (error instanceof ReplayDocumentError) return UNREADABLE_UNSERVED_REWRITE;
        throw error;
    }
}

/**
 * Raise `rewriteEpoch` by one and return the new value. Runs inside the
 * caller's transaction when there is one, so the raise commits with the
 * change it records. Returns null, writing nothing, when the document or a
 * counter cannot be read (such a session keeps its old behaviour) or the write
 * lost every compare-and-swap attempt; `unreadable` tells the two apart.
 */
export function raiseRewriteEpoch(db: Database, sessionId: string): number | null {
    let raised: number | null = null;
    let unreadable = false;
    const written = updateReplayDocument(db, sessionId, (doc) => {
        const current = doc.version === 2 ? counter(doc[REWRITE_EPOCH_KEY]) : 0;
        const served = doc.version === 2 ? counter(doc[SERVED_EPOCH_KEY]) : 0;
        if (current === null || served === null) {
            unreadable = true;
            return false;
        }
        raised = Math.max(current, served) + 1;
        doc.version = 2;
        doc[REWRITE_EPOCH_KEY] = raised;
        return true;
    });
    if (!written) sessionLog(sessionId, "saved-change counter: raise not written");
    return written && !unreadable ? raised : null;
}

/**
 * Take back this pass's raise when its drain and cleanup lanes saved nothing
 * after all: only `raised` itself is taken back, and only while no served
 * request has carried it and no other writer raised past it. A pass refused
 * later then leaves no debt for a change it never saved.
 */
export function lowerRewriteEpoch(db: Database, sessionId: string, raised: number): boolean {
    return updateReplayDocument(db, sessionId, (doc) => {
        if (doc.version !== 2) return false;
        const rewriteEpoch = counter(doc[REWRITE_EPOCH_KEY]);
        const servedEpoch = counter(doc[SERVED_EPOCH_KEY]);
        if (rewriteEpoch !== raised || servedEpoch === null || servedEpoch >= raised) return false;
        doc[REWRITE_EPOCH_KEY] = Math.max(raised - 1, servedEpoch);
        return true;
    });
}

/**
 * Record that a served main request carried `epoch`, the `rewriteEpoch` value
 * its pass read at entry or raised itself. Never lowers the stored value and
 * never goes above the stored `rewriteEpoch`, so a change saved by another
 * writer while the pass ran stays owed. Writes nothing when the stored value
 * already covers `epoch`, which is every pass that is not a rebuild.
 */
export function recordServedRewriteEpoch(db: Database, sessionId: string, epoch: number): boolean {
    return updateReplayDocument(db, sessionId, (doc) => {
        if (doc.version !== 2) return false;
        const rewriteEpoch = counter(doc[REWRITE_EPOCH_KEY]);
        const servedEpoch = counter(doc[SERVED_EPOCH_KEY]);
        if (rewriteEpoch === null || servedEpoch === null) return false;
        const next = Math.min(epoch, rewriteEpoch);
        if (next <= servedEpoch) return false;
        doc[SERVED_EPOCH_KEY] = next;
        return true;
    });
}
