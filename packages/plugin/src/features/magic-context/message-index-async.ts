import { runSessionWarmupWorker } from "../../hooks/magic-context/raw-ordinal-warmup";
import type {
    RawMessage,
    RawMessageLeadIn,
    RawMessageOrdinalAnchor,
    RawMessageParts,
} from "../../hooks/magic-context/read-session-raw";
import { scheduleAfterBootQuiet } from "../../plugin/boot-quiet";
import { getHarness } from "../../shared/harness";
import { log, sessionLog } from "../../shared/logger";
import {
    type Database,
    getSqliteDatabasePath,
    indexCoordinationInput,
    withSqliteBackgroundWriter,
    withSqliteNonWaitingBackgroundWriter,
} from "../../shared/sqlite";
import {
    getDirtyIndexFloor,
    getLastIndexedOrdinal,
    getMessageIndexReconciliationStartOrdinal,
    getMessageIndexSourceIdentity,
    getUndoneIndexBoundary,
    indexedIdAt,
    indexMessagesAfterOrdinal,
    indexSingleMessage,
    isMessageIndexReconciledThrough,
    isMessageIndexSourceCurrent,
    MessageIndexDiverged,
    MessageIndexPageOutdated,
    markMessageIndexDirty,
    readIndexFloor,
    readMessageIndexUndoRevision,
} from "./message-index";
import { type IndexWorkerMeasurements, liveWritesOf } from "./message-index-bounded";
import type { createMessageIndexReconciler } from "./message-index-reconcile-client";
import { isSearchTextSwept, type SweepHost, sweepSearchTexts } from "./message-index-sweep";
import {
    findDivergence,
    findKeptOnBranch,
    findKeptOrdinal,
    getHighestIndexedOrdinal,
    type IsHostMessageAt,
    indexedMessage,
    markMessagesUndone,
    removeUndoneRows,
    type UndoneRemovalProgress,
} from "./message-index-undo";

// Session teardown prevents queued indexing from starting; workers check cancellation before COMMIT.
const indexCancellations = new Map<string, Set<Int32Array>>();
const sessionEpochs = new Map<string, number>();
/** An undo the host announced and the store does not have yet. */
interface UnrecordedUndo {
    /** The last kept ordinal. It is found once and stays known while the store is busy. */
    kept?: number;
    /** The index does not know the removed message, or the host named none: ask the host. */
    ask: boolean;
}

/**
 * Sessions with such an undo. Search returns no message of them: until the record
 * exists, nothing else tells undone rows from kept ones. An undo stays here until it can
 * be answered, because a host that cannot be read says nothing about what it kept.
 */
const unrecordedUndos = new Map<string, UnrecordedUndo>();
/**
 * Messages of an open session whose live index write failed or was dropped by an
 * undo. A reader can locate their position, but the next reconciliation takes the
 * text at that position from the host, not from an earlier message object.
 */
const unwrittenMessages = new Map<string, Map<string, IncrementalMessageSource>>();
/** Only IDs and ordinals may outlive the session's readers. */
const detachedUnwritten = new Map<string, Map<string, number | undefined>>();

function rememberUnwrittenMessage(
    sessionId: string,
    messageId: string,
    source: IncrementalMessageSource,
): void {
    const messages = unwrittenMessages.get(sessionId) ?? new Map();
    unwrittenMessages.set(sessionId, messages.set(messageId, source));
}

/** Changes whenever queued raw-message work belongs to an obsolete history. */
export function getMessageIndexEpoch(sessionId: string): number {
    return sessionEpochs.get(sessionId) ?? 0;
}

export function isMessageIndexSearchable(sessionId: string): boolean {
    return !unrecordedUndos.has(sessionId);
}
const workerMeasurements = new WeakMap<Database, Map<string, IndexWorkerMeasurements>>();
export function getIndexWorkerMeasurements(
    db: Database,
    sessionId: string,
): IndexWorkerMeasurements | undefined {
    return workerMeasurements.get(db)?.get(sessionId);
}

/**
 * Detect SQLite "database is locked" errors so the async indexer can
 * downgrade them to a one-line warning instead of a stack trace.
 *
 * Why we tolerate them: incremental indexing is best-effort. Any BUSY
 * conflict is fully recoverable by the next reconciliation pass (which
 * re-reads `last_indexed_ordinal` and indexes everything missed). A
 * single SQLITE_BUSY here just means another writer (concurrent
 * transform on a different session, dreamer task, second OpenCode
 * instance) held the WAL writer lock past our 5s `busy_timeout`.
 * Throwing turns a normal busy-window into a stack trace in user logs
 * without changing the eventual indexing outcome — reconciliation fills
 * in any missed rows automatically the next time
 * `scheduleReconciliation` runs.
 */
function isDatabaseLockedError(error: unknown): boolean {
    if (!error || typeof error !== "object") return false;
    const e = error as { code?: unknown; message?: unknown };
    if (typeof e.code === "string") {
        if (e.code === "SQLITE_BUSY" || e.code === "SQLITE_LOCKED") return true;
    }
    if (typeof e.message === "string") {
        if (/database is locked/i.test(e.message)) return true;
        if (/sqlite_(busy|locked)/i.test(e.message)) return true;
    }
    return false;
}

/**
 * Event-driven message-history FTS indexing.
 *
 * v0.17 removes indexing from the `searchMessages()` hot path. Search now only
 * runs an FTS5 SELECT; writes happen through three asynchronous triggers:
 *
 * 1. Live incremental indexing: terminal `message.updated` events schedule a
 *    single-message read and `indexSingleMessage()` insert/replace. Events are
 *    debounced per message for 100ms and completed revisions are keyed by the
 *    source version plus normalized-content hash.
 * 2. Per-session lazy reconciliation: a transform/hook touch schedules
 *    a catch-up pass. Hosts exposing getRevision also catch up after appends. It resumes from
 *    `message_history_index.last_indexed_ordinal`, rewinds from any recorded
 *    dirty floor left by a failed incremental write, inserts missing rows, and
 *    advances the watermark to `messages.length`. Before it appends anything it
 *    compares the end of the index with the host.
 * 3. Revert/delete handling: an undo keeps the rows of every message the host
 *    still has at the same position. The last kept ordinal is stored first,
 *    which hides the undone rows from searches in every process. Those rows are
 *    then deleted in bounded steps and reconciliation continues behind the kept
 *    part (`message-index-undo.ts`).
 *
 * Concurrency: all writes for one session go through a module-scope async lock
 * (`sessionLocks`). Work for different sessions can run in parallel; work for
 * the same session chains behind the prior Promise, so reconciliation, live
 * inserts, and undo removal cannot double-insert or race the watermark.
 *
 * The index of a chat is always a copy of one history, without a gap, from the first
 * message to its end. A live write therefore only replaces the text of the same message,
 * or appends behind an end that is the host's as well (`indexSingleMessage`). Anything
 * else is left to a reconciliation. That is why one equal id proves the common part.
 *
 * Watermark semantics: `last_indexed_ordinal` means every message with ordinal
 * <= watermark has been processed (inserted when indexable, skipped otherwise).
 */

const INCREMENTAL_DEBOUNCE_MS = 100;
const RECONCILIATION_BATCH_SIZE = 100;
const MAX_STALE_PAGE_ATTEMPTS = 3;
const MAX_STALL_REASONS_PER_SESSION = 8;

/** So many messages in front of a finished one may be missing, and are written with it. */
const MAX_LEAD_IN = 20;

interface PendingUndo {
    source?: MessageReconciliationSource;
}

interface PendingIncrementalWrite {
    source: IncrementalMessageSource;
    resolved?: { id: string; ordinal: number };
    again?: true;
}

type QueuedIncrementalWrite = { timer: ReturnType<typeof setTimeout> } & Omit<
    PendingIncrementalWrite,
    "again"
>;

class MagicContextMessageIndexHeapHolder {
    readonly reconciledSessions = new Set<string>();
    readonly reconciledSnapshots = new Map<
        string,
        {
            revision: number;
            count: number;
            after?: RawMessageOrdinalAnchor;
            /** While the host still has this message, no undo changed the count. */
            lastId?: string;
        }
    >();
    /** The source of the newest request, for work that a live write has to leave to a run. */
    readonly sources = new Map<string, MessageReconciliationSource>();
    readonly stalledSessions = new Map<string, Set<string>>();
    readonly reconciliationScheduledSessions = new Set<string>();
    readonly reconciliationQueuedSources = new Map<string, MessageReconciliationSource>();
    /**
     * Requests dropped because a run for the session was already in flight. That run
     * may have read the store before the request's messages landed, so the run's
     * settle replays the request once with the source it carried.
     */
    readonly reconciliationRerunRequests = new Map<string, MessageReconciliationSource>();
    /** Sessions whose last run ended before the host's end, so that one more run follows. */
    readonly repeatedRuns = new Set<string>();
    /** The timer of the next run per session, when the last one ended without its work done. */
    readonly runTimers = new Map<string, ReturnType<typeof setTimeout>>();
    readonly clearAndReindexScheduledSessions = new Map<string, PendingUndo>();
    /**
     * Sessions whose last indexed message was read again. It can have been indexed half
     * written, and a change of the branch can have shortened it.
     */
    readonly endReadSessions = new Set<string>();
    readonly sessionLocks = new Map<string, Promise<void>>();
    readonly incrementalTimers = new Map<string, QueuedIncrementalWrite>();
    /** Delayed backoff is cancellable but is not active indexing work. */
    readonly incrementalRetries = new Map<string, QueuedIncrementalWrite>();
    /** Writes that run now. `again` is set when the message changed in the meantime. */
    readonly pendingIncrementalKeys = new Map<string, PendingIncrementalWrite>();
    /** The last revision this process handled, per message. */
    readonly completedIncrementalKeys = new Map<string, string>();
    /** Comparisons of stored texts: "done", or the epoch of the one that runs. */
    readonly sweeps = new Map<string, number | "done">();
    readonly activeReconcilerBuffers = new Map<string, readonly RawMessage[]>();
}

const heapHolder = new MagicContextMessageIndexHeapHolder();

/**
 * Sources backed by the OpenCode store provide `prepare`, an off-thread warm-up
 * after which their synchronous reads count ordinals without scanning the
 * session. When it resolves false the job retries later instead of reading.
 * Sources without `prepare` are read directly.
 */
type PreparedSource = { prepare?: (sessionId: string) => Promise<boolean> };

interface RevisionedSource {
    /** Append-only host sequence; unchanged sessions need no history count or page read. */
    getRevision?(sessionId: string): number;
    getCountAfterRevision?(sessionId: string, after: number, through: number): number;
    /** The sequence number of one stored message, in the same order as the revision. */
    orderOf?(sessionId: string, messageId: string): number | null;
    /** One stored message by its id, without its position. */
    findPartsById?(sessionId: string, messageId: string): RawMessageParts | null;
    /** The ids behind a position; empty for a message the host cannot reach. */
    readIds?(sessionId: string, afterOrdinal: number, limit: number): string[] | undefined;
    /** The messages directly in front of one, from `distance` positions before it on. */
    readBefore?(sessionId: string, message: RawMessage, distance: number): RawMessageLeadIn | null;
    /**
     * The ids of the present branch, also while its positions do not fit the stored ones.
     * Undefined when it cannot be read.
     */
    branchIds?(sessionId: string): readonly string[] | undefined;
    /**
     * False when the history of the last `getCount` can be older than the index. Pi
     * loses sight of a session's branch when the user switches to another session.
     */
    hasCurrentView?(): boolean;
    /** Drop a saved host view that may contain rows from before a concurrent undo. */
    discardReadView?(): void;
}

const PREPARE_RETRY_MS = 60_000;
const BUSY_RETRY_MS = 1000;

async function sourceReady(source: unknown, sessionId: string): Promise<boolean> {
    const prepare = (source as PreparedSource | null)?.prepare;
    return typeof prepare === "function" ? prepare(sessionId) : true;
}

type FullReadMessages = ((sessionId: string) => RawMessage[]) & {
    readPage?: (
        sessionId: string,
        afterOrdinal: number,
        limit: number,
        finalWatermark: number,
        after?: RawMessageOrdinalAnchor,
    ) => RawMessage[];
    getCount?: (sessionId: string) => number;
} & PreparedSource &
    RevisionedSource;

export interface BoundedMessageReconciliationSource extends PreparedSource, RevisionedSource {
    reconciliationWorker?: ReturnType<typeof createMessageIndexReconciler>;
    storePath?: string;
    readPage(
        sessionId: string,
        afterOrdinal: number,
        limit: number,
        finalWatermark: number,
        after?: RawMessageOrdinalAnchor,
    ): RawMessage[];
    getCount(sessionId: string): number;
}

export type MessageReconciliationSource = FullReadMessages | BoundedMessageReconciliationSource;
/** `readBefore` is asked in the same turn as the message, so both show one history. */
export type ReadSingleMessage = ((sessionId: string, messageId: string) => RawMessage | null) &
    PreparedSource &
    Pick<RevisionedSource, "readBefore"> & {
        /** The stored message (or its predecessor) to re-read if this write is cancelled. */
        recoveryId?: string | null;
    };
type IncrementalMessageSource = ReadSingleMessage | RawMessage;

function defer(fn: () => void): void {
    const immediate = (globalThis as { setImmediate?: (callback: () => void) => unknown })
        .setImmediate;
    if (typeof immediate === "function") {
        inRootAsyncContext(() => immediate(fn));
        return;
    }
    inRootAsyncContext(() => setTimeout(fn, 0));
}

function yieldToEventLoop(): Promise<void> {
    return new Promise((resolve) => defer(resolve));
}

function runWithSessionLock(
    sessionId: string,
    operation: () => Promise<void> | void,
): Promise<void> {
    const previous = heapHolder.sessionLocks.get(sessionId) ?? Promise.resolve();
    const run = previous
        .catch(() => undefined)
        .then(async () => {
            await operation();
        });

    heapHolder.sessionLocks.set(sessionId, run);
    run.finally(() => {
        if (heapHolder.sessionLocks.get(sessionId) === run) {
            heapHolder.sessionLocks.delete(sessionId);
        }
    }).catch(() => undefined);

    return run;
}

function logIndexingError(sessionId: string, action: string, error: unknown): void {
    if (isDatabaseLockedError(error)) {
        // Concise warning, no stack trace. Reconciliation catches up later.
        sessionLog(
            sessionId,
            `message FTS async ${action} skipped (database busy; will retry on next reconciliation)`,
        );
        return;
    }
    sessionLog(
        sessionId,
        `message FTS async ${action} failed: ${error instanceof Error ? error.message : String(error)}`,
    );
    log(`[message-index-async] ${action} failed for ${sessionId}:`, error);
}

function serializedMessageBytes(messages: readonly RawMessage[]): number {
    try {
        return Buffer.byteLength(JSON.stringify(messages));
    } catch {
        return 0;
    }
}

function logReconciliationStall(sessionId: string, reason: string): void {
    const reasons = heapHolder.stalledSessions.get(sessionId) ?? new Set<string>();
    if (reasons.has(reason) || reasons.size >= MAX_STALL_REASONS_PER_SESSION) return;
    reasons.add(reason);
    heapHolder.stalledSessions.set(sessionId, reasons);
    sessionLog(sessionId, `message FTS reconciliation stalled: ${reason}; will retry`);
}

/** The host's message count, its single messages, and what it has at an indexed position. */
function hostHistory(
    sessionId: string,
    source: MessageReconciliationSource,
    known?: { count: number; revision?: number; all?: readonly RawMessage[] | null },
) {
    const all =
        known?.all ?? (source.readPage || typeof source !== "function" ? null : source(sessionId));
    const revision = known ? known.revision : source.getRevision?.(sessionId);
    let counted = known?.count ?? all?.length;
    const count = () =>
        (counted ??=
            (revision !== undefined && source.getCountAfterRevision
                ? source.getCountAfterRevision(sessionId, -1, revision)
                : source.getCount?.(sessionId)) ?? 0);
    let lastRead: RawMessage | undefined;
    const messageAt = (ordinal: number): RawMessage | undefined => {
        if (all) return all.find((message) => message.ordinal === ordinal);
        if (lastRead?.ordinal !== ordinal)
            lastRead = source.readPage?.(sessionId, ordinal - 1, 1, ordinal)[0];
        return lastRead;
    };
    const isHostMessageAt: IsHostMessageAt = (messageId, ordinal) => {
        if (source.orderOf && source.getCountAfterRevision && revision !== undefined) {
            // Counting from the end stays small near the end, where an undo is. The
            // paged read would walk every row before the position.
            const order = source.orderOf(sessionId, messageId);
            return (
                order !== null &&
                count() - source.getCountAfterRevision(sessionId, order, revision) === ordinal
            );
        }
        const id = source.readIds?.(sessionId, ordinal - 1, 1)?.[0] ?? messageAt(ordinal)?.id;
        // Pi counts positions its branch no longer reaches, without an id.
        return id ? id === messageId : undefined;
    };
    return {
        count,
        isHostMessageAt,
        /** The host's message that the index has at `ordinal`. */
        read: (messageId: string, ordinal: number): RawMessageParts | null | undefined =>
            // OpenCode finds a message by its id with one lookup, but not by its position.
            source.findPartsById ? source.findPartsById(sessionId, messageId) : messageAt(ordinal),
        /** The same for one step of the comparison: by position, several in one pass. */
        readForStep(): SweepHost["readMessage"] {
            let page = new Map<number, RawMessage>();
            let size = 4;
            return (messageId, ordinal, through) => {
                if (source.findPartsById) return source.findPartsById(sessionId, messageId);
                if (!source.readPage) return messageAt(ordinal);
                if (!page.has(ordinal)) {
                    const last = Math.min(through, ordinal + size - 1);
                    const read = source.readPage(sessionId, ordinal - 1, last - ordinal + 1, last);
                    page = new Map(read.map((message) => [message.ordinal, message]));
                    size *= 2;
                }
                return page.get(ordinal);
            };
        },
    };
}

/**
 * What an announced undo left of the index, or undefined when the host cannot tell now.
 * An unreadable host never means that nothing is left.
 */
function findKeptByHost(
    db: Database,
    sessionId: string,
    source: MessageReconciliationSource,
    ready: boolean,
): number | undefined {
    if (source.branchIds) {
        const ids = source.branchIds(sessionId);
        return ids && findKeptOnBranch(db, sessionId, ids);
    }
    if (!ready) return undefined;
    const host = hostHistory(sessionId, source);
    return findKeptOrdinal(db, sessionId, host.count(), host.isHostMessageAt);
}

/**
 * The lead-in of a message that a live write appends: the host's message at the end of
 * the index, and those between. Undefined when the message is not behind the end, or too
 * far. The write then leaves the message to a reconciliation.
 */
function readLeadIn(
    db: Database,
    sessionId: string,
    source: IncrementalMessageSource,
    message: RawMessage,
): RawMessageLeadIn | undefined {
    const distance = message.ordinal - getLastIndexedOrdinal(db, sessionId);
    if (distance < 1 || distance > MAX_LEAD_IN + 1 || typeof source !== "function")
        return undefined;
    return source.readBefore?.(sessionId, message, distance) ?? undefined;
}

/**
 * Make reconciliation start at the lowest unwritten message, also in a later process.
 * A message without a recorded source is new, or older versions indexed it before
 * they recorded sources. Only its own source can tell its position then, so such a
 * message stays remembered while the host cannot be read.
 */
function storeUnwrittenPosition(db: Database, sessionId: string, hostIsReadable = true): void {
    const messages = unwrittenMessages.get(sessionId);
    if (!messages) return;
    const lastIndexed = getLastIndexedOrdinal(db, sessionId);
    const positions: number[] = [];
    const unknown = new Map<string, IncrementalMessageSource>();
    for (const [messageId, source] of messages) {
        const recorded = indexedMessage(db, sessionId, messageId)?.ordinal;
        if (recorded !== undefined) positions.push(recorded);
        else if (typeof source !== "function") {
            // Reconciliation reads everything behind the last indexed position anyway.
            if (source.ordinal <= lastIndexed) positions.push(source.ordinal);
        } else if (!hostIsReadable) unknown.set(messageId, source);
        else
            try {
                const message = source(sessionId, messageId);
                if (
                    message &&
                    message.ordinal <= lastIndexed &&
                    !isMessageIndexSourceCurrent(db, sessionId, message)
                )
                    positions.push(message.ordinal);
            } catch {
                unknown.set(messageId, source);
            }
    }
    if (positions.length > 0)
        withSqliteBackgroundWriter(() =>
            markMessageIndexDirty(db, sessionId, Math.min(...positions)),
        );
    if (unknown.size > 0) unwrittenMessages.set(sessionId, unknown);
    else unwrittenMessages.delete(sessionId);
}

/** Convert cancelled reads into one rewind point using the newly opened history. */
function storeDetachedPosition(
    db: Database,
    sessionId: string,
    source?: MessageReconciliationSource,
    revision?: number,
    count = 0,
): void {
    const messages = detachedUnwritten.get(sessionId);
    if (!messages) return;
    const through = getLastIndexedOrdinal(db, sessionId);
    if (through === 0) {
        detachedUnwritten.delete(sessionId);
        return;
    }
    let floor = through + 1;
    let ids: Map<string, number> | undefined;
    const stored = source ? undefined : new Set<string>();
    for (const [id, ordinal] of messages) {
        const recorded = indexedMessage(db, sessionId, id)?.ordinal;
        if (recorded !== undefined || ordinal !== undefined) {
            floor = Math.min(floor, recorded ?? floor, ordinal ?? floor);
            stored?.add(id);
        } else if (!source) {
            continue;
        } else if (revision !== undefined && source.orderOf && source.getCountAfterRevision) {
            const order = source.orderOf(sessionId, id);
            if (order !== null)
                floor = Math.min(
                    floor,
                    count - source.getCountAfterRevision(sessionId, order, revision),
                );
        } else if (source.readIds) {
            if (!ids) {
                const positions = new Map<string, number>();
                const prefix = source.readIds(sessionId, 0, through);
                if (!prefix) floor = 1;
                prefix?.forEach((value, index) => {
                    if (messages.has(value) && !positions.has(value))
                        positions.set(value, index + 1);
                });
                ids = positions;
            }
            floor = Math.min(floor, ids.get(id) ?? floor);
        } else {
            // A legacy index row may not have a recorded source, and this reader
            // cannot locate the ID. Do not silently skip a possible old edit.
            floor = 1;
        }
    }
    if (floor <= through)
        withSqliteBackgroundWriter(() => markMessageIndexDirty(db, sessionId, floor));
    if (stored) for (const id of stored) messages.delete(id);
    if (!stored || messages.size === 0) detachedUnwritten.delete(sessionId);
}

/** Delete the rows an undo left behind, one bounded transaction at a time. */
async function removeUndoneIndexRows(
    db: Database,
    sessionId: string,
    worker: ReturnType<typeof createMessageIndexReconciler> | undefined,
    current: () => boolean,
): Promise<void> {
    let progress: UndoneRemovalProgress | undefined;
    let useWorker = Boolean(worker);
    let retryDelay = 25;
    while (current()) {
        let done: boolean;
        if (useWorker && worker) {
            const result = await worker.removeUndone({ sessionId, progress });
            if (result.kind === "cancelled") return;
            if (result.kind === "busy") {
                await new Promise<void>((resolve) => setTimeout(resolve, retryDelay));
                retryDelay = Math.min(retryDelay * 2, 1000);
                continue;
            }
            if (result.kind !== "removed") {
                if (result.kind !== "unavailable")
                    worker.logFallback(
                        sessionId,
                        result.kind === "deadline" ? "request-deadline" : `worker ${result.kind}`,
                    );
                useWorker = false;
                continue;
            }
            ({ done, progress } = result);
        } else {
            ({ done, progress } = withSqliteBackgroundWriter(() =>
                removeUndoneRows(db, sessionId, progress),
            ));
            if (!done) await yieldToEventLoop();
        }
        retryDelay = 25;
        if (done) {
            if (progress?.removed)
                sessionLog(
                    sessionId,
                    `message FTS undo kept the messages through ordinal ${progress.boundary} and removed ${progress.removed}`,
                );
            return;
        }
    }
}

/**
 * Compare a chat's stored texts and ids once per chat, in the background.
 * It runs beside the reconciliations of the session and takes the session lock for
 * one step at a time, so live writes and new messages do not wait for it.
 */
async function sweepSession(
    db: Database,
    sessionId: string,
    source: MessageReconciliationSource,
    epoch: number,
): Promise<void> {
    const worker = typeof source === "function" ? undefined : source.reconciliationWorker;
    const hostPath = typeof source === "function" ? undefined : source.storePath;
    const current = () => getMessageIndexEpoch(sessionId) === epoch && !worker?.disposed;
    let history: ReturnType<typeof hostHistory> | undefined;
    const nextPage = async (useWorker: boolean) => {
        if (useWorker && worker && hostPath) {
            const result = await worker.sweep({ hostPath, sessionId });
            return result.kind === "swept" ? result : { ...result, repaired: 0 };
        }
        try {
            let read: SweepHost["readMessage"] | undefined;
            const assertCurrentView = () => {
                if (source.hasCurrentView?.() === false)
                    throw new Error("the session's present history cannot be read");
            };
            const host: SweepHost = {
                readMessage: (...message) => {
                    assertCurrentView();
                    history ??= hostHistory(sessionId, source);
                    read ??= history.readForStep();
                    return read(...message);
                },
                readIds: (after, limit) => {
                    assertCurrentView();
                    return source.readIds?.(sessionId, after, limit) ?? [];
                },
            };
            return withSqliteBackgroundWriter(() => sweepSearchTexts(db, sessionId, host));
        } catch (error) {
            if (isDatabaseLockedError(error)) return { kind: "busy" as const, repaired: 0 };
            throw error;
        }
    };
    let useWorker = Boolean(worker && hostPath);
    let retryDelay = 25;
    let repaired = 0;
    let done = false;
    const release = useWorker ? worker?.hold() : undefined;
    try {
        if (!useWorker && !(await sourceReady(source, sessionId))) return;
        while (current() && !done) {
            // Other work of the session just ended in this turn, or the page before.
            await yieldToEventLoop();
            let result: Awaited<ReturnType<typeof nextPage>> | undefined;
            await runWithSessionLock(sessionId, async () => {
                if (current()) result = await nextPage(useWorker);
            });
            if (!result) return;
            repaired += result.repaired;
            if ("state" in result) {
                if (result.state === "waiting") return;
                if (result.state === "diverged") {
                    // The run removes the rows behind the difference and goes on there.
                    // It starts this comparison again, from the stored position.
                    requestReconciliation(db, sessionId);
                    return;
                }
                done = result.state === "done";
                retryDelay = 25;
            } else if (result.kind === "busy") {
                await new Promise<void>((resolve) => setTimeout(resolve, retryDelay));
                retryDelay = Math.min(retryDelay * 2, 1000);
            } else if (result.kind === "cancelled") return;
            else useWorker = false;
        }
        if (repaired > 0)
            sessionLog(sessionId, `message FTS replaced ${repaired} outdated search texts`);
    } finally {
        // An undo or a return to the session can have started another comparison. An
        // unfinished one goes on from the stored position after a later reconciliation.
        if (heapHolder.sweeps.get(sessionId) === epoch) {
            if (done) heapHolder.sweeps.set(sessionId, "done");
            else heapHolder.sweeps.delete(sessionId);
        }
        await release?.();
    }
}

function startSweep(
    db: Database,
    sessionId: string,
    source: MessageReconciliationSource,
    epoch: number,
): void {
    const known = heapHolder.sweeps.get(sessionId);
    if (known === "done" || known === epoch) return;
    const swept = isSearchTextSwept(db, sessionId);
    heapHolder.sweeps.set(sessionId, swept ? "done" : epoch);
    if (!swept)
        void sweepSession(db, sessionId, source, epoch).catch((error) =>
            logIndexingError(sessionId, "comparison of stored texts", error),
        );
}

/**
 * Read the last indexed message once more. A process can end while an answer is written,
 * and then no event finishes it; a change of the branch can take a part of it.
 */
async function readEndAgain(
    db: Database,
    sessionId: string,
    source: MessageReconciliationSource,
    host: ReturnType<typeof hostHistory>,
): Promise<void> {
    const ordinal = getLastIndexedOrdinal(db, sessionId);
    const id = indexedIdAt(db, sessionId, ordinal);
    if (!id || ordinal > host.count() || source.hasCurrentView?.() === false) return;
    const message = host.read(id, ordinal);
    if (message?.id !== id) return;
    const current = { ...message, ordinal };
    if (!isMessageIndexSourceCurrent(db, sessionId, current))
        await indexSingleMessageOffThread(db, sessionId, current);
}

/**
 * How a run ended. "early" is before the end that the host had when the run began, for
 * example because the host changed under it. A run that an undo or the end of the
 * session stopped is "done": nothing of it is left to do.
 */
type RunOutcome = "done" | "early" | "unready" | "busy";

async function reconcileSessionIndex(
    db: Database,
    sessionId: string,
    readMessages: MessageReconciliationSource,
    epoch: number,
): Promise<RunOutcome> {
    const worker =
        typeof readMessages === "function" ? undefined : readMessages.reconciliationWorker;
    const hostPath = typeof readMessages === "function" ? undefined : readMessages.storePath;
    if (worker?.disposed) return "done";
    // Wait for the warm-up outside the session lock, so live indexing of this
    // session is not held behind it.
    const undoRevision = readMessageIndexUndoRevision(db, sessionId);
    if (!(await sourceReady(readMessages, sessionId))) {
        logReconciliationStall(sessionId, "raw message reader is not ready");
        return "unready";
    }
    let complete = false;
    let outcome: RunOutcome = "done";
    await runWithSessionLock(sessionId, async () => {
        const current = () => getMessageIndexEpoch(sessionId) === epoch && !worker?.disposed;
        if (!current()) return;
        if (!readMessages.getRevision && heapHolder.reconciledSessions.has(sessionId)) return;

        outcome = "early";
        worker?.begin();
        let fallbackSnapshot: RawMessage[] | null = null;
        try {
            const fullReader = typeof readMessages === "function" ? readMessages : null;
            const revision = readMessages.getRevision?.(sessionId);
            const snapshot = heapHolder.reconciledSnapshots.get(sessionId);
            // An undo by another process deletes the last message of the snapshot, and its
            // count is wrong from then on.
            const previous =
                snapshot &&
                (!readMessages.orderOf ||
                    (snapshot.lastId !== undefined &&
                        readMessages.orderOf(sessionId, snapshot.lastId) !== null))
                    ? snapshot
                    : undefined;
            const finalWatermark =
                previous && revision === previous.revision
                    ? previous.count
                    : revision !== undefined && readMessages.getCountAfterRevision
                      ? previous && revision > previous.revision
                          ? previous.count +
                            readMessages.getCountAfterRevision(
                                sessionId,
                                previous.revision,
                                revision,
                            )
                          : readMessages.getCountAfterRevision(sessionId, -1, revision)
                      : readMessages.getCount
                        ? readMessages.getCount(sessionId)
                        : (fallbackSnapshot = fullReader?.(sessionId) ?? []).length;
            const host = hostHistory(sessionId, readMessages, {
                count: finalWatermark,
                revision,
                all: fallbackSnapshot,
            });
            if (detachedUnwritten.has(sessionId) && readMessages.hasCurrentView?.() === false) {
                outcome = "unready";
                return;
            }
            type Search = (view: typeof host) => number | undefined;
            /**
             * Another message at an indexed position proves an undo that nobody recorded.
             * Another process can change the host between two reads of one search, so a
             * second one from the beginning has to give the same answer.
             */
            const recordDivergence = (search: Search, view = host): boolean => {
                // An older view of a branch shows messages that are gone by now.
                if (readMessages.hasCurrentView?.() === false) return false;
                const kept = search(view);
                if (kept === undefined || search(hostHistory(sessionId, readMessages)) !== kept)
                    return false;
                withSqliteBackgroundWriter(() => markMessagesUndone(db, sessionId, kept));
                return true;
            };
            const atEnd: Search = (view) =>
                findDivergence(db, sessionId, view.count(), view.isHostMessageAt);
            const compareAgain = (search: Search) =>
                recordDivergence(search, hostHistory(sessionId, readMessages));
            const compareBefore = (ordinal: number) =>
                compareAgain((view) =>
                    findKeptOrdinal(
                        db,
                        sessionId,
                        Math.min(view.count(), ordinal - 1),
                        view.isHostMessageAt,
                    ),
                );
            if (
                (!previous || revision !== previous.revision) &&
                getUndoneIndexBoundary(db, sessionId) === null
            )
                recordDivergence(atEnd);
            storeUnwrittenPosition(db, sessionId);
            storeDetachedPosition(db, sessionId, readMessages, revision, finalWatermark);
            let cursor = getMessageIndexReconciliationStartOrdinal(db, sessionId);
            let after = cursor === previous?.count ? previous.after : undefined;

            let useWorker = Boolean(worker && hostPath);
            let retryDelay = 25;
            let staleAttempts = 0;
            for (;;) {
                if (!current()) return;
                // Another process can record an undo between two pages.
                if (getUndoneIndexBoundary(db, sessionId) !== null) {
                    await removeUndoneIndexRows(db, sessionId, worker, current);
                    if (!current()) return;
                    cursor = getMessageIndexReconciliationStartOrdinal(db, sessionId);
                    after = undefined;
                    staleAttempts = 0;
                }
                if (!heapHolder.endReadSessions.has(sessionId)) {
                    await readEndAgain(db, sessionId, readMessages, host);
                    if (!current()) return;
                    heapHolder.endReadSessions.add(sessionId);
                    cursor = getMessageIndexReconciliationStartOrdinal(db, sessionId);
                }
                if (cursor >= finalWatermark) break;
                if (useWorker && worker && hostPath && staleAttempts < MAX_STALE_PAGE_ATTEMPTS) {
                    const result = await worker.page({
                        hostPath,
                        sessionId,
                        cursor,
                        watermark: finalWatermark,
                        after,
                        previousId: indexedIdAt(db, sessionId, cursor),
                    });
                    if (!current() || result.kind === "cancelled") return;
                    if (result.kind === "committed") {
                        cursor = result.cursor;
                        after = result.after;
                        retryDelay = 25;
                        staleAttempts = 0;
                        continue;
                    }
                    if (result.kind === "diverged") {
                        if (!compareBefore(result.ordinal)) break;
                        continue;
                    }
                    if (result.kind === "busy" || result.kind === "stale") {
                        if (result.kind === "stale" && compareAgain(atEnd)) continue;
                        logReconciliationStall(
                            sessionId,
                            result.kind === "busy" ? "database busy" : "source changed",
                        );
                        const lastCursor = cursor;
                        cursor = getMessageIndexReconciliationStartOrdinal(db, sessionId);
                        after = undefined;
                        if (cursor !== lastCursor) staleAttempts = 0;
                        if (cursor >= finalWatermark) break;
                        if (result.kind === "busy" || ++staleAttempts < MAX_STALE_PAGE_ATTEMPTS) {
                            await new Promise<void>((resolve) => setTimeout(resolve, retryDelay));
                            if (!current()) return;
                            retryDelay = Math.min(retryDelay * 2, 1000);
                            const retryCursor = getMessageIndexReconciliationStartOrdinal(
                                db,
                                sessionId,
                            );
                            if (retryCursor !== cursor) staleAttempts = 0;
                            cursor = retryCursor;
                            continue;
                        }
                        worker.logFallback(sessionId, "source changed");
                    }
                    if (result.kind === "gap") break;
                    if (
                        result.kind === "unavailable" ||
                        result.kind === "deadline" ||
                        result.kind === "error" ||
                        result.kind === "cooldown"
                    )
                        useWorker = false;
                    if (result.kind === "cooldown")
                        worker.logFallback(sessionId, "worker cooldown");
                    if (result.kind === "deadline" || result.kind === "error") {
                        worker.logFallback(
                            sessionId,
                            result.kind === "deadline" ? "request-deadline" : "worker error",
                        );
                        cursor = getMessageIndexReconciliationStartOrdinal(db, sessionId);
                        after = undefined;
                        if (cursor >= finalWatermark) break;
                    }
                    if (result.kind === "fallback") worker.logFallback(sessionId, result.reason);
                }
                const pageEnd = Math.min(finalWatermark, cursor + RECONCILIATION_BATCH_SIZE);
                const floor = { ...readIndexFloor(db, sessionId), undoRevision };
                const messages = readMessages.readPage
                    ? readMessages.readPage(
                          sessionId,
                          cursor,
                          RECONCILIATION_BATCH_SIZE,
                          finalWatermark,
                          after,
                      )
                    : (fallbackSnapshot ?? []).filter(
                          (message) => message.ordinal > cursor && message.ordinal <= pageEnd,
                      );
                const first = messages[0];
                const previousId =
                    first && cursor > 0 && first.ordinal === cursor + 1
                        ? readMessages.readBefore?.(sessionId, first, 1)?.previousId
                        : undefined;
                const retainedMessages = fallbackSnapshot ?? messages;
                heapHolder.activeReconcilerBuffers.set(sessionId, retainedMessages);

                if (!current()) return;
                try {
                    withSqliteBackgroundWriter(() =>
                        indexMessagesAfterOrdinal(
                            db,
                            sessionId,
                            messages,
                            cursor,
                            pageEnd,
                            floor,
                            previousId ? { ordinal: cursor, id: previousId } : undefined,
                        ),
                    );
                } catch (error) {
                    if (error instanceof MessageIndexDiverged) {
                        if (!compareBefore(error.ordinal)) break;
                        continue;
                    }
                    if (error instanceof MessageIndexPageOutdated) throw error;
                    if (!worker || !isDatabaseLockedError(error)) throw error;
                    logReconciliationStall(sessionId, "database busy");
                    heapHolder.activeReconcilerBuffers.delete(sessionId);
                    await new Promise<void>((resolve) => setTimeout(resolve, retryDelay));
                    if (!current()) return;
                    const retryCursor = getMessageIndexReconciliationStartOrdinal(db, sessionId);
                    if (retryCursor !== cursor) staleAttempts = 0;
                    cursor = retryCursor;
                    after = undefined;
                    retryDelay = Math.min(retryDelay * 2, 1000);
                    continue;
                } finally {
                    if (worker) heapHolder.activeReconcilerBuffers.delete(sessionId);
                }
                const nextCursor = getMessageIndexReconciliationStartOrdinal(db, sessionId);
                if (nextCursor <= cursor) {
                    if (getUndoneIndexBoundary(db, sessionId) === null) break;
                    // The page was refused because another process recorded an undo
                    // while it was read. Remove those rows and go on behind them.
                    await yieldToEventLoop();
                    continue;
                }
                retryDelay = 25;
                staleAttempts = 0;
                cursor = nextCursor;
                const last = messages.at(-1);
                // Only seek from a row whose ordinal matches the durable progress.
                // Empty/filtered pages may advance farther than the last hydrated row.
                after =
                    last?.ordinal === cursor && typeof last.createdAt === "number"
                        ? { timeCreated: last.createdAt, id: last.id }
                        : undefined;

                if (cursor < finalWatermark) {
                    // One bounded page is the maximum synchronous work per event-loop
                    // turn. The timer-backed await lets host I/O run before the next
                    // source read and writer transaction.
                    await yieldToEventLoop();
                }
            }

            if (!current()) return;
            if (isMessageIndexReconciledThrough(db, sessionId, finalWatermark)) {
                outcome = "done";
                heapHolder.reconciledSessions.add(sessionId);
                // A shorter history can be another store's, which proves nothing here.
                complete =
                    finalWatermark > 0 && finalWatermark >= getHighestIndexedOrdinal(db, sessionId);
                if (revision !== undefined) {
                    // A rebase may already cover the entire store. Capture its last
                    // row once so later appends start with a keyset seek, not OFFSET.
                    if (!useWorker && !after && finalWatermark > 0 && readMessages.readPage) {
                        const last = readMessages
                            .readPage(sessionId, finalWatermark - 1, 1, finalWatermark)
                            .at(-1);
                        if (last?.ordinal === finalWatermark && typeof last.createdAt === "number")
                            after = { timeCreated: last.createdAt, id: last.id };
                    }
                    heapHolder.reconciledSnapshots.set(sessionId, {
                        revision,
                        count: finalWatermark,
                        after,
                        lastId: indexedIdAt(db, sessionId, finalWatermark),
                    });
                }
            } else {
                logReconciliationStall(
                    sessionId,
                    `gap after ordinal ${cursor} (store count ${finalWatermark})`,
                );
            }
        } finally {
            heapHolder.activeReconcilerBuffers.delete(sessionId);
            await worker?.retire();
        }
    });
    if (complete && getMessageIndexEpoch(sessionId) === epoch)
        startSweep(db, sessionId, readMessages, epoch);
    return outcome;
}

function clearRunTimer(sessionId: string): void {
    clearTimeout(heapHolder.runTimers.get(sessionId));
    heapHolder.runTimers.delete(sessionId);
}

/**
 * Run a reconciliation and decide what follows. Every run ends here, so no request can
 * get lost: a run that did not reach the host's end is followed by exactly one more.
 * When that one ends early as well, the session rests until the next touch.
 */
async function runReconciliation(
    db: Database,
    sessionId: string,
    source: MessageReconciliationSource,
    epoch: number,
    settleFirst?: () => Promise<boolean>,
): Promise<void> {
    const isObsolete = () => getMessageIndexEpoch(sessionId) !== epoch;
    if (isObsolete()) return;
    clearRunTimer(sessionId);
    const before = heapHolder.reconciledSnapshots.get(sessionId);
    let outcome: RunOutcome;
    try {
        const settled = !settleFirst || (await settleFirst());
        if (isObsolete()) return;
        outcome = "unready";
        if (settled) {
            let staleAttempts = 0;
            let furthestConflict = -1;
            for (;;) {
                try {
                    outcome = await reconcileSessionIndex(db, sessionId, source, epoch);
                    break;
                } catch (error) {
                    if (!(error instanceof MessageIndexPageOutdated)) throw error;
                    source.discardReadView?.();
                    // A competing indexer may win each page, but then the next read
                    // starts farther along. Bound retries when no one is advancing.
                    const cursor = getMessageIndexReconciliationStartOrdinal(db, sessionId);
                    if (cursor > furthestConflict) {
                        furthestConflict = cursor;
                        staleAttempts = 0;
                    }
                    if (++staleAttempts >= MAX_STALE_PAGE_ATTEMPTS) throw error;
                    await yieldToEventLoop();
                    if (isObsolete()) return;
                }
            }
        }
        const snapshot = heapHolder.reconciledSnapshots.get(sessionId);
        // Messages that arrived during the run need another one, as if it had just begun.
        if (
            outcome === "done" &&
            snapshot !== undefined &&
            snapshot !== before &&
            !isObsolete() &&
            source.getRevision !== undefined &&
            source.getRevision(sessionId) !== snapshot.revision
        )
            heapHolder.reconciliationRerunRequests.set(sessionId, source);
    } catch (error) {
        if (isObsolete()) return;
        if (settleFirst) logIndexingError(sessionId, "clear and reindex", error);
        else
            logReconciliationStall(
                sessionId,
                error instanceof Error ? error.message : String(error),
            );
        outcome = isDatabaseLockedError(error) ? "busy" : "early";
    }
    if (isObsolete()) return;
    heapHolder.reconciliationScheduledSessions.delete(sessionId);
    const isRepeated = heapHolder.repeatedRuns.delete(sessionId);
    if (outcome === "done" || outcome === "early") {
        const follows = heapHolder.reconciliationRerunRequests.has(sessionId);
        if (outcome === "early" && !isRepeated) heapHolder.repeatedRuns.add(sessionId);
        replayDroppedReconciliation(db, sessionId);
        if (follows || outcome === "done" || isRepeated) return;
    } else heapHolder.reconciliationRerunRequests.delete(sessionId);
    // The timer reads the store afresh, which covers any request dropped during this run.
    const timer = inRootAsyncContext(() =>
        setTimeout(
            () => {
                heapHolder.runTimers.delete(sessionId);
                const newest = heapHolder.sources.get(sessionId) ?? source;
                scheduleReconciliation(db, sessionId, newest);
            },
            outcome === "unready" ? PREPARE_RETRY_MS : BUSY_RETRY_MS,
        ),
    );
    timer.unref?.();
    clearRunTimer(sessionId);
    heapHolder.runTimers.set(sessionId, timer);
}

export function scheduleReconciliation(
    db: Database,
    sessionId: string,
    readMessages: MessageReconciliationSource,
): void {
    if (typeof readMessages !== "function" && readMessages.reconciliationWorker?.disposed) return;
    heapHolder.sources.set(sessionId, readMessages);
    if (unrecordedUndos.has(sessionId)) {
        // A normal append reconciliation must not certify the old watermark
        // while an undo still waits to be recorded or needs a retry.
        if (!heapHolder.clearAndReindexScheduledSessions.has(sessionId))
            startUndo(db, sessionId, readMessages);
        return;
    }
    const epoch = getMessageIndexEpoch(sessionId);
    if (!readMessages.getRevision && heapHolder.reconciledSessions.has(sessionId)) return;
    if (heapHolder.reconciliationScheduledSessions.has(sessionId)) {
        // The run in flight can be past its last store read (for example, while it
        // retires its writer), so remember this request for that run's settle.
        heapHolder.reconciliationRerunRequests.set(sessionId, readMessages);
        return;
    }
    heapHolder.reconciliationScheduledSessions.add(sessionId);
    heapHolder.reconciliationQueuedSources.set(sessionId, readMessages);

    scheduleAfterBootQuiet(() =>
        defer(() => {
            if (getMessageIndexEpoch(sessionId) !== epoch) return;
            const source = heapHolder.reconciliationQueuedSources.get(sessionId);
            heapHolder.reconciliationQueuedSources.delete(sessionId);
            if (source) void runReconciliation(db, sessionId, source, epoch);
        }),
    );
}

/**
 * Replays, once, a request that was dropped while the session's previous run was in
 * flight. A replay that finds nothing new settles without scheduling anything else.
 */
function replayDroppedReconciliation(db: Database, sessionId: string): void {
    const source = heapHolder.reconciliationRerunRequests.get(sessionId);
    if (!source) return;
    heapHolder.reconciliationRerunRequests.delete(sessionId);
    scheduleReconciliation(db, sessionId, source);
}

/** Let the next run compare the end of the index with the host and read what is missing. */
function requestReconciliation(db: Database, sessionId: string): void {
    heapHolder.reconciledSessions.delete(sessionId);
    const source = heapHolder.sources.get(sessionId);
    if (source) scheduleReconciliation(db, sessionId, source);
}

/** Use the cancellable queue for delayed retries as well as the first debounce. */
function retryIncrementalIndex(
    db: Database,
    sessionId: string,
    messageId: string,
    key: string,
    delay: number,
    source: IncrementalMessageSource,
    resolved?: PendingIncrementalWrite["resolved"],
): void {
    const timer = setTimeout(() => {
        const queued = heapHolder.incrementalRetries.get(key);
        if (queued?.timer !== timer) return;
        heapHolder.incrementalRetries.delete(key);
        scheduleIncrementalIndex(db, sessionId, messageId, queued.source);
    }, delay);
    timer.unref?.();
    heapHolder.incrementalRetries.set(key, { timer, source, resolved });
}

export function scheduleIncrementalIndex(
    db: Database,
    sessionId: string,
    messageId: string,
    messageSource: IncrementalMessageSource,
): void {
    const schedulingKey = `${sessionId}\u0000${messageId}`;
    const epoch = sessionEpochs.get(sessionId) ?? 0;
    const running = heapHolder.pendingIncrementalKeys.get(schedulingKey);
    if (running) {
        // The write can have read the message already, so it runs once more after this.
        running.source = messageSource;
        running.again = true;
        return;
    }

    clearTimeout(heapHolder.incrementalTimers.get(schedulingKey)?.timer);
    clearTimeout(heapHolder.incrementalRetries.get(schedulingKey)?.timer);
    heapHolder.incrementalRetries.delete(schedulingKey);

    // Restart the settle window for every update. OpenCode can repeat a terminal
    // message.updated event as its final parts land; a trailing debounce reads the
    // authoritative message once after that burst instead of once per timer window.
    const timer = inRootAsyncContext(() =>
        setTimeout(() => {
            heapHolder.incrementalTimers.delete(schedulingKey);
            const write: PendingIncrementalWrite = {
                source: messageSource,
            };
            heapHolder.pendingIncrementalKeys.set(schedulingKey, write);
            const indexMessage = async () => {
                if (
                    (sessionEpochs.get(sessionId) ?? 0) !== epoch ||
                    !heapHolder.pendingIncrementalKeys.has(schedulingKey)
                )
                    return;
                // This attempt writes the message or remembers it again.
                unwrittenMessages.get(sessionId)?.delete(messageId);
                const message =
                    typeof messageSource === "function"
                        ? messageSource(sessionId, messageId)
                        : messageSource;
                if (!message) {
                    // The host removed it, or cannot place it now. Only a run can tell.
                    if (typeof messageSource === "function" && messageSource.recoveryId) {
                        detachUnwrittenMessage(sessionId, messageId, messageSource);
                        heapHolder.reconciledSessions.delete(sessionId);
                    }
                    requestReconciliation(db, sessionId);
                    return;
                }
                write.resolved = { id: message.id, ordinal: message.ordinal };

                const revision = getMessageIndexSourceIdentity(message);
                if (heapHolder.completedIncrementalKeys.get(schedulingKey) === revision) return;

                const currentWatermark = getLastIndexedOrdinal(db, sessionId);
                if (
                    message.ordinal <= currentWatermark &&
                    isMessageIndexSourceCurrent(db, sessionId, message)
                ) {
                    heapHolder.completedIncrementalKeys.set(schedulingKey, revision);
                    return;
                }

                const leadIn = readLeadIn(db, sessionId, messageSource, message);
                const wasReconciled = heapHolder.reconciledSessions.delete(sessionId);
                storeUnwrittenPosition(db, sessionId);
                storeDetachedPosition(db, sessionId);
                await indexSingleMessageOffThread(db, sessionId, message, leadIn);
                if (
                    (sessionEpochs.get(sessionId) ?? 0) !== epoch ||
                    !heapHolder.pendingIncrementalKeys.has(schedulingKey)
                )
                    return;
                if (!isMessageIndexSourceCurrent(db, sessionId, message)) {
                    requestReconciliation(db, sessionId);
                    return;
                }
                const finalWatermark = getLastIndexedOrdinal(db, sessionId);
                if (
                    wasReconciled &&
                    isMessageIndexReconciledThrough(db, sessionId, finalWatermark)
                ) {
                    heapHolder.reconciledSessions.add(sessionId);
                }
                heapHolder.completedIncrementalKeys.set(schedulingKey, revision);
            };
            void sourceReady(messageSource, sessionId)
                .then(async (ready) => {
                    if ((sessionEpochs.get(sessionId) ?? 0) !== epoch) return;
                    if (ready)
                        return settleUndo(
                            db,
                            sessionId,
                            heapHolder.sources.get(sessionId),
                            epoch,
                            indexMessage,
                        );
                    // Try again after PREPARE_RETRY_MS. A later reconciliation of the
                    // session also indexes this message, in a later process as well.
                    rememberUnwrittenMessage(sessionId, messageId, write.source);
                    retryIncrementalIndex(
                        db,
                        sessionId,
                        messageId,
                        schedulingKey,
                        PREPARE_RETRY_MS,
                        write.source,
                    );
                    return runWithSessionLock(sessionId, () => {
                        try {
                            storeUnwrittenPosition(db, sessionId, false);
                            if (getDirtyIndexFloor(db, sessionId) !== null)
                                heapHolder.reconciledSessions.delete(sessionId);
                        } catch (error) {
                            logIndexingError(sessionId, "record of an unwritten message", error);
                        }
                    });
                })
                .catch((error) => {
                    if ((sessionEpochs.get(sessionId) ?? 0) !== epoch) return;
                    heapHolder.reconciledSessions.delete(sessionId);
                    rememberUnwrittenMessage(sessionId, messageId, write.source);
                    logIndexingError(sessionId, `incremental index for ${messageId}`, error);
                    if (isDatabaseLockedError(error))
                        retryIncrementalIndex(
                            db,
                            sessionId,
                            messageId,
                            schedulingKey,
                            BUSY_RETRY_MS,
                            write.source,
                            write.resolved,
                        );
                    else requestReconciliation(db, sessionId);
                })
                .finally(() => {
                    if ((sessionEpochs.get(sessionId) ?? 0) !== epoch) return;
                    heapHolder.pendingIncrementalKeys.delete(schedulingKey);
                    if (write.again)
                        scheduleIncrementalIndex(db, sessionId, messageId, write.source);
                });
        }, INCREMENTAL_DEBOUNCE_MS),
    );

    heapHolder.incrementalTimers.set(schedulingKey, { timer, source: messageSource });
}

/** FTS segment merges and WAL checkpoints at COMMIT must not run on the event loop. */
export async function indexSingleMessageOffThread(
    db: Database,
    sessionId: string,
    message: RawMessage,
    leadIn?: RawMessageLeadIn,
): Promise<boolean> {
    const path = getSqliteDatabasePath(db);
    if (!path) {
        let inserted = false;
        for (const write of liveWritesOf(message, leadIn))
            inserted = withSqliteBackgroundWriter(() =>
                indexSingleMessage(
                    db,
                    sessionId,
                    write.message,
                    undefined,
                    undefined,
                    undefined,
                    write.previousId,
                ),
            );
        return inserted;
    }
    const cancellation = new Int32Array(new SharedArrayBuffer(4));
    const active = indexCancellations.get(sessionId) ?? new Set<Int32Array>();
    active.add(cancellation);
    indexCancellations.set(sessionId, active);
    const result = await runSessionWarmupWorker(
        {
            path,
            sessionId,
            indexMessage: message,
            indexLeadIn: leadIn,
            harness: getHarness(),
            indexCancellation: cancellation.buffer as SharedArrayBuffer,
            ...indexCoordinationInput(),
        },
        {},
    ).finally(() => {
        active.delete(cancellation);
        if (active.size === 0) indexCancellations.delete(sessionId);
    });
    if (!("inserted" in result))
        throw new Error("failure" in result ? result.detail : "unexpected indexing worker reply");
    if (result.measurements) {
        const sessions = workerMeasurements.get(db) ?? new Map();
        sessions.set(sessionId, result.measurements);
        workerMeasurements.set(db, sessions);
        if (result.measurements.skipped)
            log(
                `[magic-context] incremental FTS skipped oversized source ${message.id} (${result.measurements.sourceBytes} bytes); identity and progress persisted`,
            );
    }
    return result.inserted;
}

/**
 * Bring an undo to its end: record it in the store when that is still to be done, and
 * delete the rows it left. Both hold the session lock, so a live write of the session
 * waits behind them and then finds the kept part; `write` runs under the same lock. An
 * undo that another process recorded and did not finish is finished here as well.
 * False while the host cannot tell what the undo kept.
 */
async function settleUndo(
    db: Database,
    sessionId: string,
    source: MessageReconciliationSource | undefined,
    epoch: number,
    write?: () => Promise<void>,
): Promise<boolean> {
    const ready = !unrecordedUndos.get(sessionId)?.ask || (await sourceReady(source, sessionId));
    const worker = typeof source === "function" ? undefined : source?.reconciliationWorker;
    const current = () => getMessageIndexEpoch(sessionId) === epoch && !worker?.disposed;
    await runWithSessionLock(sessionId, async () => {
        if (getMessageIndexEpoch(sessionId) !== epoch) return;
        const undo = unrecordedUndos.get(sessionId);
        if (undo?.ask) {
            const kept = source && findKeptByHost(db, sessionId, source, ready);
            if (kept !== undefined) {
                // The host answers after all undos it announced, so its answer includes an
                // undo whose position was known already.
                undo.kept = kept;
                undo.ask = false;
                // Another branch can begin inside the last common message.
                heapHolder.endReadSessions.delete(sessionId);
            }
        }
        if (undo && !undo.ask) {
            const { kept = 0 } = undo;
            withSqliteBackgroundWriter(() => markMessagesUndone(db, sessionId, kept));
            unrecordedUndos.delete(sessionId);
        }
        if (getUndoneIndexBoundary(db, sessionId) !== null) {
            worker?.begin();
            try {
                await removeUndoneIndexRows(db, sessionId, worker, current);
            } finally {
                await worker?.retire();
            }
        }
        if (getMessageIndexEpoch(sessionId) === epoch) await write?.();
    });
    return !unrecordedUndos.has(sessionId);
}

/**
 * Bring the index in line with a history that lost messages at its end or moved to
 * another branch. Messages the host still has at the same position keep their rows
 * and stay searchable. `removedMessageId` is the first message the host removed. When
 * the index has it, its position is all that is needed, on every attempt, and the undone
 * rows disappear from search before this function returns.
 */
export function scheduleClearAndReindex(
    db: Database,
    sessionId: string,
    readMessages: MessageReconciliationSource,
    removedMessageId?: string,
): void {
    const worker =
        typeof readMessages === "function" ? undefined : readMessages.reconciliationWorker;
    if (worker?.disposed) return;
    const undo = unrecordedUndos.get(sessionId) ?? { ask: false };
    let removed: number | undefined;
    try {
        if (removedMessageId !== undefined)
            removed = indexedMessage(db, sessionId, removedMessageId)?.ordinal;
    } catch (error) {
        logIndexingError(sessionId, "position of a removed message", error);
    }
    if (removed === undefined) undo.ask = true;
    else undo.kept = Math.min(undo.kept ?? removed - 1, removed - 1);
    unrecordedUndos.set(sessionId, undo);
    startUndo(db, sessionId, readMessages);
}

/**
 * Stop the work on the old history, record the undo, and go on behind the kept part.
 * Recording it and deleting its rows does not wait for boot quiet, as live writes do not
 * either: until then other processes can find the undone text, and no message that
 * follows the undo can be indexed. Only the reconciliation waits.
 */
function startUndo(
    db: Database,
    sessionId: string,
    readMessages: MessageReconciliationSource,
): void {
    if (typeof readMessages !== "function") readMessages.reconciliationWorker?.cancel(sessionId);
    heapHolder.sources.set(sessionId, readMessages);
    invalidateIncrementalWork(sessionId);
    heapHolder.reconciliationQueuedSources.delete(sessionId);
    const epoch = getMessageIndexEpoch(sessionId);
    heapHolder.reconciledSessions.delete(sessionId);
    heapHolder.reconciledSnapshots.delete(sessionId);
    heapHolder.reconciliationScheduledSessions.add(sessionId);

    const undo = unrecordedUndos.get(sessionId);
    if (undo && !undo.ask && undo.kept !== undefined) {
        const { kept } = undo;
        try {
            withSqliteNonWaitingBackgroundWriter(() => markMessagesUndone(db, sessionId, kept));
            unrecordedUndos.delete(sessionId);
        } catch (error) {
            logIndexingError(sessionId, "undo record", error);
        }
    }

    const existing = heapHolder.clearAndReindexScheduledSessions.get(sessionId);
    const pending: PendingUndo = existing ?? { source: readMessages };
    pending.source = readMessages;
    heapHolder.repeatedRuns.delete(sessionId);
    clearRunTimer(sessionId);
    if (!existing) heapHolder.clearAndReindexScheduledSessions.set(sessionId, pending);
    const settle = () => {
        const isWaiting = heapHolder.clearAndReindexScheduledSessions.get(sessionId) === pending;
        if (getMessageIndexEpoch(sessionId) !== epoch || !isWaiting) return;
        void settleUndo(db, sessionId, pending.source, epoch).catch((error) => {
            if (getMessageIndexEpoch(sessionId) !== epoch) return;
            logIndexingError(sessionId, "undo record", error);
            if (isDatabaseLockedError(error))
                inRootAsyncContext(() => setTimeout(settle, BUSY_RETRY_MS)).unref?.();
        });
    };
    defer(settle);
    if (existing) return;

    scheduleAfterBootQuiet(() => {
        defer(() => {
            if (heapHolder.clearAndReindexScheduledSessions.get(sessionId) !== pending) return;
            // Coalesce removals only until the work starts. A later removal bumps the
            // epoch, which stops this run, and schedules its own.
            heapHolder.clearAndReindexScheduledSessions.delete(sessionId);
            const { source } = pending;
            if (!source) return;
            const startEpoch = getMessageIndexEpoch(sessionId);
            void runReconciliation(db, sessionId, source, startEpoch, () =>
                settleUndo(db, sessionId, source, startEpoch),
            );
        });
    });
}

export interface MessageIndexQueueHeapStats {
    queueLength: number;
    sources: number;
    reconciliationScheduled: number;
    incrementalTimers: number;
    pendingIncremental: number;
    activeSessionLocks: number;
    completedIncrementalKeys: number;
    activeBufferMessages: number;
    activeBufferBytes: number;
}

/** Live async-index holder counts used by the opt-in heap diagnostic RPC. */
export function getMessageIndexQueueHeapStats(): MessageIndexQueueHeapStats {
    return {
        queueLength:
            heapHolder.reconciliationScheduledSessions.size +
            heapHolder.incrementalTimers.size +
            heapHolder.pendingIncrementalKeys.size +
            [...heapHolder.sweeps.values()].filter((state) => state !== "done").length,
        sources: heapHolder.sources.size,
        reconciliationScheduled: heapHolder.reconciliationScheduledSessions.size,
        incrementalTimers: heapHolder.incrementalTimers.size,
        pendingIncremental: heapHolder.pendingIncrementalKeys.size,
        activeSessionLocks: heapHolder.sessionLocks.size,
        completedIncrementalKeys: heapHolder.completedIncrementalKeys.size,
        activeBufferMessages: [...heapHolder.activeReconcilerBuffers.values()].reduce(
            (sum, messages) => sum + messages.length,
            0,
        ),
        activeBufferBytes: [...heapHolder.activeReconcilerBuffers.values()].reduce(
            (sum, messages) => sum + serializedMessageBytes(messages),
            0,
        ),
    };
}

export function isSessionReconciled(sessionId: string): boolean {
    return heapHolder.reconciledSessions.has(sessionId);
}

export function clearSessionTracking(sessionId: string): void {
    invalidateIncrementalWork(sessionId, true);
    const pending = heapHolder.clearAndReindexScheduledSessions.get(sessionId);
    if (pending) pending.source = undefined;
    heapHolder.clearAndReindexScheduledSessions.delete(sessionId);
    heapHolder.reconciledSessions.delete(sessionId);
    heapHolder.reconciledSnapshots.delete(sessionId);
    heapHolder.endReadSessions.delete(sessionId);
    heapHolder.sources.delete(sessionId);
    heapHolder.sweeps.delete(sessionId);
    heapHolder.stalledSessions.delete(sessionId);
    heapHolder.reconciliationScheduledSessions.delete(sessionId);
    heapHolder.reconciliationQueuedSources.delete(sessionId);
    heapHolder.reconciliationRerunRequests.delete(sessionId);
    heapHolder.repeatedRuns.delete(sessionId);
    clearRunTimer(sessionId);
    heapHolder.sessionLocks.delete(sessionId);
    heapHolder.activeReconcilerBuffers.delete(sessionId);
}

/**
 * Forget a source whose plugin instance has closed. OpenCode 2 unloads idle folders,
 * and a source reaches everything that its folder's setup created. A session that
 * another open folder reads by now keeps that folder's source.
 */
export function releaseReconciliationSource(source: MessageReconciliationSource): void {
    for (const held of [heapHolder.sources, heapHolder.reconciliationRerunRequests]) {
        for (const [sessionId, current] of held) {
            if (current === source) held.delete(sessionId);
        }
    }
}

export function forgetDeletedSessionIndex(sessionId: string): void {
    clearSessionTracking(sessionId);
    unrecordedUndos.delete(sessionId);
    unwrittenMessages.delete(sessionId);
    detachedUnwritten.delete(sessionId);
}

function detachUnwrittenMessage(
    sessionId: string,
    messageId: string,
    source: IncrementalMessageSource,
    resolved?: PendingIncrementalWrite["resolved"],
): void {
    const id =
        typeof source !== "function"
            ? source.id
            : (resolved?.id ?? (source.recoveryId === undefined ? messageId : source.recoveryId));
    // Pi emits an append before it has an entry ID. Its new position is already
    // covered by the normal catch-up beyond the watermark.
    if (id === null) return;
    const ordinal = typeof source !== "function" ? source.ordinal : resolved?.ordinal;
    const messages = detachedUnwritten.get(sessionId) ?? new Map<string, number | undefined>();
    const earlier = messages.get(id);
    messages.set(
        id,
        earlier === undefined
            ? ordinal
            : ordinal === undefined
              ? earlier
              : Math.min(earlier, ordinal),
    );
    detachedUnwritten.set(sessionId, messages);
}

function invalidateIncrementalWork(sessionId: string, leaving = false): void {
    sessionEpochs.set(sessionId, (sessionEpochs.get(sessionId) ?? 0) + 1);
    for (const cancellation of indexCancellations.get(sessionId) ?? [])
        Atomics.store(cancellation, 0, 1);

    const prefix = `${sessionId}\u0000`;
    for (const queue of [heapHolder.incrementalTimers, heapHolder.incrementalRetries]) {
        for (const [key, { timer, source, resolved }] of queue) {
            if (key.startsWith(prefix)) {
                clearTimeout(timer);
                queue.delete(key);
                if (leaving)
                    detachUnwrittenMessage(sessionId, key.slice(prefix.length), source, resolved);
                else rememberUnwrittenMessage(sessionId, key.slice(prefix.length), source);
            }
        }
    }

    for (const [key, { source, resolved }] of heapHolder.pendingIncrementalKeys) {
        if (key.startsWith(prefix)) {
            heapHolder.pendingIncrementalKeys.delete(key);
            if (leaving)
                detachUnwrittenMessage(sessionId, key.slice(prefix.length), source, resolved);
            else rememberUnwrittenMessage(sessionId, key.slice(prefix.length), source);
        }
    }
    for (const key of heapHolder.completedIncrementalKeys.keys()) {
        if (key.startsWith(prefix)) heapHolder.completedIncrementalKeys.delete(key);
    }
    if (leaving) {
        for (const [id, source] of unwrittenMessages.get(sessionId) ?? [])
            detachUnwrittenMessage(sessionId, id, source);
        unwrittenMessages.delete(sessionId);
    }
}

export function __resetMessageIndexAsyncForTests(): void {
    for (const sessionId of indexCancellations.keys()) clearSessionTracking(sessionId);
    unrecordedUndos.clear();
    unwrittenMessages.clear();
    detachedUnwritten.clear();
    heapHolder.clearAndReindexScheduledSessions.clear();
    for (const queue of [heapHolder.incrementalTimers, heapHolder.incrementalRetries]) {
        for (const { timer } of queue.values()) clearTimeout(timer);
        queue.clear();
    }
    heapHolder.reconciledSessions.clear();
    heapHolder.reconciledSnapshots.clear();
    heapHolder.endReadSessions.clear();
    heapHolder.sources.clear();
    heapHolder.sweeps.clear();
    heapHolder.stalledSessions.clear();
    heapHolder.reconciliationScheduledSessions.clear();
    heapHolder.reconciliationQueuedSources.clear();
    heapHolder.reconciliationRerunRequests.clear();
    heapHolder.repeatedRuns.clear();
    for (const timer of heapHolder.runTimers.values()) clearTimeout(timer);
    heapHolder.runTimers.clear();
    heapHolder.sessionLocks.clear();
    heapHolder.pendingIncrementalKeys.clear();
    heapHolder.completedIncrementalKeys.clear();
    heapHolder.activeReconcilerBuffers.clear();
}

import { inRootAsyncContext } from "../../shared/sqlite";
