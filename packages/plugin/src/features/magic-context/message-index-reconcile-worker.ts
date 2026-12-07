import { createHash } from "node:crypto";
import { setTimeout as delay } from "node:timers/promises";
import type { RawMessageOrdinalAnchor } from "../../hooks/magic-context/read-session-raw";
import {
    type Database,
    isTransientSqliteError,
    withIndexChunk,
    withSqliteBackgroundWriter,
} from "../../shared/sqlite";
import { rawMessagePage } from "../../v2/hooks/store";
import { V2StoreReader, type V2StoreReaderPool } from "../../v2/store-reader";
import {
    getDirtyIndexFloor,
    getMessageIndexReconciliationStartOrdinal,
    indexBoundedMessagePage,
    MESSAGE_INDEX_MAX_FTS_BYTES,
    MessageIndexPageTooLarge,
    type MessageIndexSource,
    toMessageIndexSource,
} from "./message-index";

const MAX_RAW_BYTES = 8 * 1024 * 1024;
const MAX_BATCH_BYTES = 256 * 1024;
const MAX_BATCH_ROWS = 100;
const TEST_GATE_MS = 5_000;

export interface ReconcilePageInput {
    hostPath: string;
    sessionId: string;
    cursor: number;
    watermark: number;
    after?: RawMessageOrdinalAnchor;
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
    | { kind: "fallback"; reason: "raw-row-limit" | "dirty-byte-limit" | "legacy-unmapped" };

export async function reconcileFtsPage(
    db: Database,
    input: ReconcilePageInput,
    writeGate?: SharedArrayBuffer,
    readers?: V2StoreReaderPool,
): Promise<ReconcilePageResult> {
    const cancellation = new Int32Array(input.cancelled);
    const current = () => Atomics.load(cancellation, 0) === 0;
    if (!current()) return { kind: "cancelled" };
    const host = new V2StoreReader(input.hostPath, readers);
    try {
        let revision = host.reconciliationRevision();
        if (revision === null) return { kind: "stale" };
        const sources: MessageIndexSource[] = [];
        const dirty = getDirtyIndexFloor(db, input.sessionId) !== null;
        let bytes = 0;
        let end = input.cursor;
        let after = input.after;
        let short = false;
        const expectedEnd = Math.min(input.watermark, input.cursor + MAX_BATCH_ROWS);
        const fingerprints: string[] = [];
        const stamp = (row: unknown) =>
            createHash("sha256").update(JSON.stringify(row)).digest("hex");
        while (end < expectedEnd) {
            if (!current()) return { kind: "cancelled" };
            const row = host.reconciliationRow(input.sessionId, end, after?.id, MAX_RAW_BYTES);
            if (row === "oversized") {
                if (dirty || sources.length === 0)
                    return { kind: "fallback", reason: "raw-row-limit" };
                break;
            }
            const message = row && rawMessagePage([row], end)[0];
            if (!message) {
                short = true;
                break;
            }
            const source = toMessageIndexSource(message);
            const size = Buffer.byteLength(source.content);
            if (size > MESSAGE_INDEX_MAX_FTS_BYTES) {
                source.content = "";
                source.ftsSkippedBytes = size;
            } else {
                if (dirty && bytes + size > MAX_BATCH_BYTES)
                    return { kind: "fallback", reason: "dirty-byte-limit" };
                if (bytes + size > MAX_BATCH_BYTES) break;
                bytes += size;
            }
            sources.push(source);
            fingerprints.push(stamp(row));
            end++;
            after =
                typeof source.createdAt === "number"
                    ? { id: source.id, timeCreated: source.createdAt }
                    : undefined;
        }
        const pageEnd = short ? expectedEnd : end;
        const wait = writeGate && new Int32Array(writeGate);
        if (wait && wait.length > 2) {
            Atomics.store(wait, 2, 1);
            Atomics.notify(wait, 2);
            const end = performance.now() + TEST_GATE_MS;
            while (!Atomics.load(wait, 1) && current() && performance.now() < end) await delay(1);
        }
        const write = (): ReconcilePageResult | undefined => {
            if (!current()) return { kind: "cancelled" };
            if (host.reconciliationRevision() !== revision) return undefined;
            if (getMessageIndexReconciliationStartOrdinal(db, input.sessionId) !== input.cursor)
                return { kind: "stale" };
            let holdMs: number | undefined;
            let writtenBytes = bytes;
            try {
                withSqliteBackgroundWriter(() =>
                    indexBoundedMessagePage(db, input.sessionId, sources, pageEnd, {
                        current,
                        start: input.cursor,
                        dirty,
                        maxBytes: MAX_BATCH_BYTES,
                        onBytes: (size) => {
                            writtenBytes = size;
                        },
                        onCommit: (ms) => {
                            holdMs = ms;
                        },
                        onBegin: wait
                            ? () => {
                                  Atomics.store(wait, 0, 1);
                                  Atomics.notify(wait, 0);
                                  Atomics.wait(wait, 1, 0, TEST_GATE_MS);
                              }
                            : undefined,
                    }),
                );
            } catch (error) {
                if (error instanceof MessageIndexPageTooLarge)
                    return { kind: "fallback", reason: error.reason };
                if (isTransientSqliteError(error)) return { kind: "busy" };
                throw error;
            }
            if (!current()) return { kind: "cancelled" };
            const cursor = getMessageIndexReconciliationStartOrdinal(db, input.sessionId);
            if (holdMs === undefined || cursor !== end) return { kind: "stale" };
            return end === input.cursor
                ? { kind: "gap" }
                : { kind: "committed", cursor, after, bytes: writtenBytes, holdMs, dirty };
        };
        if (wait && wait.length > 3 && Atomics.load(new Int32Array(input.indexCoordination), 0)) {
            Atomics.store(wait, 3, 1);
            Atomics.notify(wait, 3);
        }
        const result = await withIndexChunk(input, write);
        if (result) return result;
        // Compare this session's page without the writer permit.
        revision = host.reconciliationRevision();
        if (
            revision === null ||
            !host.matchesReconciliationPage(
                input.sessionId,
                input.cursor,
                input.after?.id,
                MAX_RAW_BYTES,
                fingerprints,
                short,
                stamp,
                current,
            )
        )
            return { kind: "stale" };
        if (host.reconciliationRevision() !== revision) return { kind: "stale" };
        return (await withIndexChunk(input, write)) ?? { kind: "stale" };
    } finally {
        host.close();
    }
}
