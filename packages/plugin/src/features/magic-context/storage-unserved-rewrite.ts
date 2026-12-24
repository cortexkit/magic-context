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
 *   a change is saved by a command (/ctx-flush) or with a new history head
 *   (raiseForHeadWrite); a pass that gets rebuild permission raises it once,
 *   in its own write, before its first lane can save anything. A raise is
 *   never taken back: a permitted pass that saves nothing and is refused costs
 *   the next pass one needless removal of kept thinking, never a wrong request;
 * - `servedEpoch` is the `rewriteEpoch` value the last served main request
 *   carried.
 *
 * While `rewriteEpoch` is greater and nothing in the process still holds the
 * change back (a live /ctx-flush that dropped something, whose own pass
 * carries it, or OpenCode's frozen replay of a refused fold), the next main
 * pass is a rebuild: it takes the `unservedRewrite` ride signal (a reason
 * the pass may rewrite already-sent bytes), lifts the signed-thinking hold, removes the kept signed
 * thinking and reports the rewrite. Only a served main pass that had rebuild
 * permission, or that raised the counter itself, sets `servedEpoch`: a refused
 * pass, or one that served old bytes
 * while holding the change back, leaves the debt for a later pass or a
 * restart. A document or counter that cannot be read is neither consulted nor
 * written: the session then behaves as it did before this record existed.
 */
import { BoundedSessionMap } from "../../shared/bounded-session-map";
import { sessionLog } from "../../shared/logger";
import type { Database } from "../../shared/sqlite";
import {
    parseReplayDocument,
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
 * selected with other columns. It accepts exactly what the document reader
 * accepts: anything the strict parser refuses is unreadable, never owed.
 */
export function unservedRewriteFromRaw(raw: string | null | undefined): UnservedRewriteState {
    try {
        return unservedRewriteFromDocument(parseReplayDocument(raw));
    } catch (error) {
        if (error instanceof ReplayDocumentError) return UNREADABLE_UNSERVED_REWRITE;
        throw error;
    }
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
 * A raise that lost every compare-and-swap attempt against other writers of
 * the replay document. The write it belongs to must fail as it would on a
 * busy store: going on would let the caller save changes that no counter
 * records (none of the document's other writers raises the counter).
 */
export class RewriteEpochRaiseLost extends Error {
    constructor(sessionId: string) {
        super(`saved-change counter raise lost every compare-and-swap attempt (${sessionId})`);
        this.name = "RewriteEpochRaiseLost";
    }
}

/**
 * What the running pass of each session knows of `rewriteEpoch`: the value it
 * read at entry, then each value it raised itself (a raise inside a head write
 * that rolled back included, so a later raise does not mistake the old value
 * for another writer's). A raise that finds any other stored value means
 * another writer (another process's /ctx-flush, for example) raised since the
 * pass read its state. That pass must not settle the other raise with its own
 * record unless it removed the kept thinking: its request may show the other
 * change in front of it.
 */
const passEpochs = new BoundedSessionMap<{ known: Set<number>; foreign: boolean }>(100);

/** Called once per pass, with the counters it read at entry. */
export function beginPassRewriteEpoch(sessionId: string, entryEpoch: number): void {
    passEpochs.set(sessionId, { known: new Set([entryEpoch]), foreign: false });
}

/** Another writer raised the counter after this pass read it (see passEpochs). */
export function passSawForeignRaise(sessionId: string): boolean {
    return passEpochs.peek(sessionId)?.foreign === true;
}

/**
 * Raise `rewriteEpoch` by one and return the new value. Runs inside the
 * caller's transaction when there is one, so the raise commits with the
 * change it records. Returns null, writing nothing, when the document or a
 * counter cannot be read (such a session keeps its old behaviour) or the
 * counter is at its largest value. Throws `RewriteEpochRaiseLost` when the
 * write lost every compare-and-swap attempt. `byPass`: the running pass of
 * this session raises (its permission or a head it writes), so the raise is
 * compared with what that pass knows; a command such as /ctx-flush is another
 * writer to that pass and leaves its record alone.
 */
export function raiseRewriteEpoch(db: Database, sessionId: string, byPass = false): number | null {
    let raised: number | null = null;
    let unreadable = false;
    let atLimit = false;
    let foreign = false;
    const pass = byPass ? passEpochs.peek(sessionId) : undefined;
    const written = updateReplayDocument(db, sessionId, (doc) => {
        const current = doc.version === 2 ? counter(doc[REWRITE_EPOCH_KEY]) : 0;
        const served = doc.version === 2 ? counter(doc[SERVED_EPOCH_KEY]) : 0;
        if (current === null || served === null) {
            unreadable = true;
            return false;
        }
        // Compared with what the running pass knows, at the moment of the
        // write (a retry reads the document again).
        foreign = pass !== undefined && !pass.known.has(current);
        // One more would not be a safe integer, and the next read would find
        // the counter unreadable: write nothing instead.
        if (Math.max(current, served) >= Number.MAX_SAFE_INTEGER) {
            atLimit = true;
            return false;
        }
        raised = Math.max(current, served) + 1;
        doc.version = 2;
        doc[REWRITE_EPOCH_KEY] = raised;
        return true;
    });
    if (atLimit) {
        if (!counterLimitLogged.has(sessionId)) {
            counterLimitLogged.set(sessionId, true);
            sessionLog(sessionId, "saved-change counter: at its largest value, not raised");
        }
        return null;
    }
    if (!written) {
        sessionLog(sessionId, "saved-change counter: raise not written");
        // The mutation ran and the document stayed readable: only the
        // compare-and-swap was lost (a missing column never reaches it).
        if (raised !== null && !unreadable) throw new RewriteEpochRaiseLost(sessionId);
        return null;
    }
    if (unreadable || raised === null) return null;
    if (pass) {
        pass.known.add(raised);
        if (foreign) pass.foreign = true;
    }
    return raised;
}

const counterLimitLogged = new BoundedSessionMap<true>(100);

/**
 * The history head a session stores for its requests: `m[0]`, `m[1]`, the
 * mural image and the cut (the last message the history head covers, after
 * which the conversation is sent as it is).
 */
export interface StoredHead {
    m0: string | null;
    m1: string | null;
    mural: string | null;
    cut: string | null;
}

const asText = (value: unknown): string | null =>
    value == null
        ? null
        : typeof value === "string"
          ? value
          : Buffer.from(value as Uint8Array).toString("utf8");

/** Read the stored head (all null when the session has no row). */
export function readStoredHead(db: Database, sessionId: string): StoredHead {
    const row = db
        .prepare(
            "SELECT cached_m0_bytes, cached_m1_bytes, cached_m0_mural_data_url, cached_m0_last_baseline_end_message_id FROM session_meta WHERE session_id = ?",
        )
        .get(sessionId) as Record<string, unknown> | null | undefined;
    return {
        m0: asText(row?.cached_m0_bytes),
        m1: asText(row?.cached_m1_bytes),
        mural: asText(row?.cached_m0_mural_data_url),
        cut: asText(row?.cached_m0_last_baseline_end_message_id),
    };
}

// Raises made by a head write, kept until the pass that wrote the head (or the
// next pass, for a head written outside any pass) takes them.
const headWriteRaises = new BoundedSessionMap<number>(100);

/**
 * Every function that stores a new history head calls this inside its own
 * write transaction, after the write: when the stored head now differs from
 * `before`, the head that earlier requests served has changed, so the counter
 * is raised in the same transaction (it commits and rolls back with the head).
 * The head is the first thing every request sends, so a head written by a pass
 * that is later refused, or outside any pass (OpenCode 2's compaction hook),
 * must never be replayed in front of signed thinking produced behind the old
 * one. A write that stores the same bytes raises nothing.
 */
export function raiseForHeadWrite(db: Database, sessionId: string, before: StoredHead): void {
    if (stagingSessions.has(sessionId)) return;
    const after = readStoredHead(db, sessionId);
    if (
        after.m0 === before.m0 &&
        after.m1 === before.m1 &&
        after.mural === before.mural &&
        after.cut === before.cut
    )
        return;
    // One head write often stores the head and then its cut in a second
    // statement: a raise this head write made already, still in the store and
    // not yet taken by a pass, covers both.
    // Only while that raise is still owed: once a served request (of this or
    // another process) has settled it, a new head is a new unserved change.
    const pending = headWriteRaises.peek(sessionId);
    if (pending !== undefined) {
        const state = readUnservedRewrite(db, sessionId);
        if (state.rewriteEpoch === pending && state.servedEpoch < pending) return;
    }
    const raised = raiseRewriteEpoch(db, sessionId, true);
    if (raised !== null) headWriteRaises.set(sessionId, raised);
}

/**
 * The raise a head write made and no pass has taken yet. While it is pending,
 * a further head write of the same session raises nothing more.
 */
export function peekHeadWriteRaise(sessionId: string): number | undefined {
    return headWriteRaises.peek(sessionId);
}

/**
 * The raise a head write made since the last call, if any. The pass that wrote
 * the head takes it as its own raise when it records what it served, so it
 * raises only once and records every head it wrote.
 */
export function takeHeadWriteRaise(sessionId: string): number | undefined {
    const raised = headWriteRaises.peek(sessionId);
    headWriteRaises.delete(sessionId);
    return raised;
}

const stagingSessions = new Set<string>();

/**
 * Run `stage`, which renders a head into the store only to read it back and
 * then puts the old head back by hand (OpenCode 2's compaction hook stages its
 * head this way). Nothing it writes is a served change, so it raises nothing;
 * the later commit of the staged head goes through a head persistence
 * function and raises there.
 */
export function stagingHeadWrite<T>(sessionId: string, stage: () => T): T {
    stagingSessions.add(sessionId);
    try {
        return stage();
    } finally {
        stagingSessions.delete(sessionId);
    }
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

/**
 * A history head no served request has carried yet although requests before it
 * carried other bytes in its place, saved outside any pass: a manual OpenCode 2
 * /compact replaced it, or older releases left it out of the last request. Holds
 * the `rewriteEpoch` of that change and the newest summary the replaced head
 * covered (see HostCheckpointCommit.previousCoverage).
 */
const HOST_CHECKPOINT_HEAD_KEY = "hostCheckpointHead";

/**
 * Save, in the transaction that commits the head, that the next served request
 * starts with other bytes than the provider cached. The live record is memory
 * only (noteHostCheckpointCommit), and a restart before the next request would
 * lose it. Call after the commit raised the counter.
 */
export function recordHostCheckpointHead(
    db: Database,
    sessionId: string,
    previousCoverage: number | null,
): void {
    updateReplayDocument(db, sessionId, (doc) => {
        const state = unservedRewriteFromDocument(doc);
        if (!state.owed) return false;
        doc[HOST_CHECKPOINT_HEAD_KEY] = { epoch: state.rewriteEpoch, previousCoverage };
        return true;
    });
}

/**
 * Save that the stored head comes back into a conversation whose last request
 * lacked it. A pass saves tags, so it cannot recognise that request again; this
 * record keeps the rebuild owed if the pass is refused or the process ends.
 */
export function recordReturningHead(db: Database, sessionId: string): void {
    db.transaction(() => {
        raiseRewriteEpoch(db, sessionId);
        recordHostCheckpointHead(db, sessionId, null);
    }).immediate();
}

/** The saved record above while no served request has carried that head yet. */
export function owedHostCheckpointHead(
    db: Database,
    sessionId: string,
): { previousCoverage: number | null } | undefined {
    let doc: ReplayDocument;
    try {
        doc = readReplayEnvelope(db, sessionId);
    } catch (error) {
        if (error instanceof ReplayDocumentError) return undefined;
        throw error;
    }
    const saved = doc[HOST_CHECKPOINT_HEAD_KEY];
    if (typeof saved !== "object" || saved === null) return undefined;
    const { epoch, previousCoverage } = saved as { epoch?: unknown; previousCoverage?: unknown };
    const state = unservedRewriteFromDocument(doc);
    if (!state.readable || typeof epoch !== "number" || epoch <= state.servedEpoch)
        return undefined;
    return { previousCoverage: typeof previousCoverage === "number" ? previousCoverage : null };
}
