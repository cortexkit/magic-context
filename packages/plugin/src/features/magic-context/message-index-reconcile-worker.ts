import type { RawMessageOrdinalAnchor } from "../../hooks/magic-context/read-session-raw";
import {
    type Database,
    isTransientSqliteError,
    withIndexChunk,
    withSqliteBackgroundWriter,
} from "../../shared/sqlite";
import { rawMessagePage } from "../../v2/hooks/store";
import { V2StoreReader, V2StoreReaderPool } from "../../v2/store-reader";
import {
    getMessageIndexReconciliationStartOrdinal,
    getReplacedTextBytes,
    indexBoundedMessagePage,
    MESSAGE_INDEX_MAX_FTS_BYTES,
    MessageIndexDiverged,
    MessageIndexPageUnmapped,
    type MessageIndexSource,
    readIndexFloor,
    readMessageIndexUndoRevision,
    toMessageIndexSource,
} from "./message-index";
import { applyComparison, compareStoredTexts, type SweepStep } from "./message-index-sweep";
import { removeUndoneRows, type UndoneRemovalProgress } from "./message-index-undo";

const MAX_RAW_BYTES = 8 * 1024 * 1024;
const MAX_BATCH_BYTES = 256 * 1024;
const MAX_BATCH_ROWS = 100;

export function createReconciliationReaderPool() {
    return new V2StoreReaderPool(1);
}

export interface ReconcilePageInput {
    hostPath: string;
    sessionId: string;
    cursor: number;
    watermark: number;
    after?: RawMessageOrdinalAnchor;
    /** The indexed message at the cursor. The page is read behind it on the host. */
    previousId?: string;
    cancelled: SharedArrayBuffer;
    indexCoordination: SharedArrayBuffer;
    indexOwner: number;
}

export type ReconcilePageResult =
    | {
          kind: "committed";
          cursor: number;
          after?: RawMessageOrdinalAnchor;
          bytes: number;
          holdMs: number;
          dirty: boolean;
      }
    | { kind: "stale" | "cancelled" | "gap" | "busy" }
    | { kind: "diverged"; ordinal: number }
    | { kind: "fallback"; reason: "raw-row-limit" | "legacy-unmapped" };

export interface UndoneRemovalInput {
    sessionId: string;
    progress?: UndoneRemovalProgress;
    cancelled: SharedArrayBuffer;
    indexCoordination: SharedArrayBuffer;
    indexOwner: number;
}

export type UndoneRemovalResult =
    | { kind: "removed"; done: boolean; progress?: UndoneRemovalProgress }
    | { kind: "cancelled" | "busy" };

/** One bounded step of deleting undone rows; see `message-index-undo.ts`. */
export function removeUndoneFtsRows(
    db: Database,
    input: UndoneRemovalInput,
): Promise<UndoneRemovalResult> {
    const cancellation = new Int32Array(input.cancelled);
    return withIndexChunk(input, () => {
        if (Atomics.load(cancellation, 0) !== 0) return { kind: "cancelled" };
        try {
            const step = withSqliteBackgroundWriter(() =>
                removeUndoneRows(db, input.sessionId, input.progress),
            );
            return { kind: "removed", ...step };
        } catch (error) {
            if (isTransientSqliteError(error)) return { kind: "busy" };
            throw error;
        }
    });
}

export interface SweepPageInput {
    hostPath: string;
    sessionId: string;
    cancelled: SharedArrayBuffer;
    indexCoordination: SharedArrayBuffer;
    indexOwner: number;
}

export type SweepPageResult = ({ kind: "swept" } & SweepStep) | { kind: "cancelled" | "busy" };

/**
 * Compare one step of stored search texts; see `message-index-sweep.ts`. The reads come
 * before the permit, because a turn that starts meanwhile waits for its holder.
 */
export async function sweepFtsPage(
    db: Database,
    input: SweepPageInput,
    readers?: V2StoreReaderPool,
): Promise<SweepPageResult> {
    const cancellation = new Int32Array(input.cancelled);
    const host = new V2StoreReader(input.hostPath, readers);
    try {
        if (Atomics.load(cancellation, 0) !== 0) return { kind: "cancelled" };
        const plan = compareStoredTexts(db, input.sessionId, {
            readMessage: (messageId) => {
                const row = host.messageById(input.sessionId, messageId);
                return row ? rawMessagePage([row], 0)[0] : null;
            },
            readIds: (after, limit) => [
                ...host.messageIdOrdinals(input.sessionId, after + 1, after + limit).keys(),
            ],
        });
        return await withIndexChunk(input, (): SweepPageResult => {
            if (Atomics.load(cancellation, 0) !== 0) return { kind: "cancelled" };
            try {
                const step = withSqliteBackgroundWriter(() =>
                    applyComparison(db, input.sessionId, plan),
                );
                return { kind: "swept", ...step };
            } catch (error) {
                if (isTransientSqliteError(error)) return { kind: "busy" };
                throw error;
            }
        });
    } finally {
        host.close();
    }
}

export interface ReconcilePageObserver {
    projected?(current: () => boolean): Promise<void> | void;
    admitting?(): void;
    began?(): void;
}

export async function reconcileFtsPage(
    db: Database,
    input: ReconcilePageInput,
    observer?: ReconcilePageObserver,
    readers?: V2StoreReaderPool,
): Promise<ReconcilePageResult> {
    const cancellation = new Int32Array(input.cancelled);
    const current = () => Atomics.load(cancellation, 0) === 0;
    if (!current()) return { kind: "cancelled" };
    const host = new V2StoreReader(input.hostPath, readers);
    try {
        const sources: MessageIndexSource[] = [];
        const floor = {
            ...readIndexFloor(db, input.sessionId),
            undoRevision: readMessageIndexUndoRevision(db, input.sessionId),
        };
        const dirty = floor.floor !== null;
        let bytes = 0;
        let rawRemaining = MAX_RAW_BYTES;
        let end = input.cursor;
        const anchorId = input.after?.id ?? input.previousId;
        let lastId = anchorId;
        let short = false;
        const expectedEnd = Math.min(input.watermark, input.cursor + MAX_BATCH_ROWS);
        const fingerprints: string[] = [];
        while (end < expectedEnd) {
            if (!current()) return { kind: "cancelled" };
            const row = host.reconciliationRow(input.sessionId, end, lastId, rawRemaining);
            if (row === "missing-anchor") return { kind: "stale" };
            if (row === "oversized") {
                if (!sources.length) return { kind: "fallback", reason: "raw-row-limit" };
                break;
            }
            if (!row) {
                short = true;
                break;
            }
            const message = rawMessagePage([row.row], end)[0]!;
            const source = toMessageIndexSource(message);
            let size = Buffer.byteLength(source.content);
            if (size > MESSAGE_INDEX_MAX_FTS_BYTES) {
                source.content = "";
                source.ftsSkippedBytes = size;
                size = 0;
            }
            // Deleting old text costs the writer as much as inserting new text.
            size += getReplacedTextBytes(db, input.sessionId, source);
            // Old text from before the size limit can fill a page by itself.
            if (bytes + size > MAX_BATCH_BYTES && sources.length > 0) break;
            bytes += size;
            sources.push(source);
            fingerprints.push(row.digest);
            rawRemaining -= row.bytes;
            end++;
            lastId = source.id;
        }
        const pageEnd = short ? expectedEnd : end;
        if (observer?.projected) await observer.projected(current);
        const write = (): ReconcilePageResult => {
            if (!current()) return { kind: "cancelled" };
            if (getMessageIndexReconciliationStartOrdinal(db, input.sessionId) !== input.cursor)
                return { kind: "stale" };
            // Compare after admission, but before opening the context write transaction.
            if (
                !host.matchesReconciliationPage(
                    input.sessionId,
                    input.cursor,
                    anchorId,
                    MAX_RAW_BYTES,
                    fingerprints,
                    short,
                    current,
                )
            )
                return { kind: current() ? "stale" : "cancelled" };
            let holdMs: number | undefined;
            try {
                withSqliteBackgroundWriter(() =>
                    indexBoundedMessagePage(db, input.sessionId, sources, pageEnd, {
                        current,
                        start: input.cursor,
                        floor,
                        ...(anchorId
                            ? { predecessor: { ordinal: input.cursor, id: anchorId } }
                            : {}),
                        onCommit: (ms) => {
                            holdMs = ms;
                        },
                        onBegin: observer?.began,
                    }),
                );
            } catch (error) {
                if (error instanceof MessageIndexPageUnmapped)
                    return { kind: "fallback", reason: "legacy-unmapped" };
                if (error instanceof MessageIndexDiverged)
                    return { kind: "diverged", ordinal: error.ordinal };
                if (isTransientSqliteError(error)) return { kind: "busy" };
                throw error;
            }
            if (!current()) return { kind: "cancelled" };
            const cursor = getMessageIndexReconciliationStartOrdinal(db, input.sessionId);
            if (holdMs === undefined || cursor !== end) return { kind: "stale" };
            if (end === input.cursor) return { kind: "gap" };
            const last = sources.at(-1);
            return {
                kind: "committed",
                cursor,
                after:
                    last && typeof last.createdAt === "number"
                        ? { id: last.id, timeCreated: last.createdAt }
                        : undefined,
                bytes,
                holdMs,
                dirty,
            };
        };
        observer?.admitting?.();
        return await withIndexChunk(input, write);
    } finally {
        host.close();
    }
}
