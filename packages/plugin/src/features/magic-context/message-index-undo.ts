import type { Database } from "../../shared/sqlite";
import { logSlowWriteTransaction } from "../../shared/write-transaction-timing";
import { clearCompressionDepthRange } from "./compression-depth-storage";
import { getMessageFtsRowidMapBackfillProgress } from "./message-fts-rowid-map";
import {
    deleteIndexedOrdinalRange,
    getUndoneIndexBoundary,
    indexedIdAt,
    messageIndexSkipKeyRange,
    messageIndexUndoneKey,
    messageIndexUndoRevisionKey,
} from "./message-index";

/**
 * Undo (a host revert, a removed message, a switch to another branch) removes
 * messages from the end of the indexed history. Only two things prove one: the host
 * announced it, or the host has another message at an indexed position. A history that
 * is merely shorter proves nothing, because it can be an older copy of the store.
 * Three separate steps keep the rest of the index and never hold the writer for long:
 *
 * 1. The last indexed message that the host still has is found: by the position of the
 *    removed message, or by comparing the two histories.
 * 2. `markMessagesUndone` records it. From that commit on no search returns a
 *    row above it and no writer adds one, in any process. The one-time comparison of
 *    stored texts can replace such a row, but it stays hidden and goes with the others.
 * 3. `removeUndoneRows` deletes those rows in bounded transactions and drops the
 *    mark with the last of them. After an interruption, whichever process next
 *    reconciles the session continues from the mark.
 */

const MAX_STEP_ROWS = 100;
const MAX_STEP_BYTES = 256 * 1024;

export function getHighestIndexedOrdinal(db: Database, sessionId: string): number {
    return nearestIndexedOrdinal(db, sessionId, Number.MAX_SAFE_INTEGER);
}

/**
 * The last position up to `through` that has a message in the index, or 0. Messages
 * indexed before their source was recorded only have an entry in the rowid map.
 */
function nearestIndexedOrdinal(db: Database, sessionId: string, through: number): number {
    const row = db
        .prepare(
            `SELECT max(
                 coalesce((SELECT max(message_ordinal) FROM message_history_source
                           WHERE session_id = ? AND message_ordinal <= ?), 0),
                 coalesce((SELECT max(message_ordinal) FROM message_fts_rowid_map
                           WHERE session_id = ? AND message_ordinal <= ?), 0)
             ) AS ordinal`,
        )
        .get(sessionId, through, sessionId, through) as { ordinal: number };
    return row.ordinal;
}

/** What the index stored about a message, or nothing when it was never indexed. */
export function indexedMessage(db: Database, sessionId: string, messageId: string) {
    return db
        .prepare(
            `SELECT message_ordinal AS ordinal, normalized_content_hash AS contentHash
             FROM message_history_source WHERE session_id = ? AND message_id = ?`,
        )
        .get(sessionId, messageId) as { ordinal: number; contentHash: string } | null | undefined;
}

/**
 * What the host has at an indexed position: the same message, another one, or
 * undefined when it cannot tell. A Pi branch can lose its first messages that way.
 */
export type IsHostMessageAt = (messageId: string, ordinal: number) => boolean | undefined;

/**
 * The last indexed ordinal up to which the index and the host hold the same
 * messages, or 0 when no common message is found.
 *
 * The index is a copy of one history, and host histories only ever grow at the end or
 * lose messages. An equal id at one position therefore proves every position before
 * it, so the search asks for single positions: backwards from the end in doubling
 * steps, then by halving the last step.
 *
 * A position the host cannot tell is no difference. It lies in front of everything the
 * host still has, so its row stays, and the search goes on behind it. A position
 * without a known message says nothing either; the nearest one before it answers for it.
 */
export function findKeptOrdinal(
    db: Database,
    sessionId: string,
    hostCount: number,
    isHostMessageAt: IsHostMessageAt,
): number {
    let kept = 0;
    // No difference is known up to `low`; the message at `high` is different.
    let low = 0;
    let high = Math.min(hostCount, getHighestIndexedOrdinal(db, sessionId)) + 1;
    const ask = (position: number) => {
        const ordinal = nearestIndexedOrdinal(db, sessionId, position);
        const id = ordinal > low ? indexedIdAt(db, sessionId, ordinal) : undefined;
        if (id !== undefined) {
            if (isHostMessageAt(id, ordinal) === false) {
                high = ordinal;
                return;
            }
            kept = ordinal;
        }
        low = position;
    };
    for (let step = 1; low === 0 && high > 1; step *= 2) ask(Math.max(1, high - step));
    while (high - low > 1) ask(low + Math.floor((high - low) / 2));
    return kept;
}

/**
 * The last common ordinal when the host has another message at the last indexed
 * position up to `through`. Undefined when nothing proves a difference.
 */
export function findDivergence(
    db: Database,
    sessionId: string,
    through: number,
    isHostMessageAt: IsHostMessageAt,
): number | undefined {
    const ordinal = nearestIndexedOrdinal(db, sessionId, through);
    const id = ordinal > 0 ? indexedIdAt(db, sessionId, ordinal) : undefined;
    if (id === undefined || isHostMessageAt(id, ordinal) !== false) return undefined;
    return findKeptOrdinal(db, sessionId, ordinal - 1, isHostMessageAt);
}

/**
 * The last indexed message that is on a branch, for a branch whose positions do not
 * fit the stored ones. A branch is a chain of parents, so a message on it proves all
 * in front of it. The search reads the index from its end, and stops there.
 */
export function findKeptOnBranch(
    db: Database,
    sessionId: string,
    branchIds: readonly string[],
): number {
    const onBranch = new Set(branchIds);
    const rows = db
        .prepare(
            `SELECT message_ordinal AS ordinal, message_id AS id FROM message_history_source
             WHERE session_id = ? AND message_id != '' ORDER BY message_ordinal DESC`,
        )
        .iterate(sessionId) as Iterable<{ ordinal: number; id: string }>;
    for (const row of rows) if (onBranch.has(row.id)) return row.ordinal;
    return 0;
}

/** Record durably that the host no longer has the messages above `kept`. */
export function markMessagesUndone(db: Database, sessionId: string, kept: number): void {
    const boundary = Math.max(0, Math.floor(kept));
    db.transaction(() => {
        // An undo that a standing mark covers deletes nothing more. It still counts: a
        // page read before it can hold messages that are gone now, and has to be refused.
        const lowest = Math.min(getUndoneIndexBoundary(db, sessionId) ?? boundary, boundary);
        db.prepare(
            "INSERT INTO schema_migrations_meta(key,value) VALUES (?,?) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        ).run(messageIndexUndoneKey(sessionId), String(lowest));
        db.prepare(
            `INSERT INTO schema_migrations_meta(key,value) VALUES (?, '1')
             ON CONFLICT(key) DO UPDATE SET value = CAST(value AS INTEGER) + 1`,
        ).run(messageIndexUndoRevisionKey(sessionId));
        // A host running an older version knows only these two columns. They make it
        // delete the undone row before it indexes a new message at the same ordinal.
        db.prepare(
            `UPDATE message_history_index
             SET last_indexed_ordinal = MIN(last_indexed_ordinal, ?),
                 dirty_floor_ordinal = CASE WHEN dirty_floor_ordinal BETWEEN 1 AND ?
                     THEN dirty_floor_ordinal ELSE ? END,
                 updated_at = MAX(updated_at + 1, ?)
             WHERE session_id = ?`,
        ).run(lowest, lowest, lowest + 1, Date.now(), sessionId);
    }).immediate();
}

/** Where a removal continues. It is only a shortcut: a new process starts from the mark. */
export interface UndoneRemovalProgress {
    boundary: number;
    stage: "unmapped" | "rows" | "keys";
    unmappedRowid: number;
    skipKey: string;
    removed: number;
}

export interface UndoneRemovalStep {
    /** No row above the mark is left and the mark is gone, or there was no mark. */
    done: boolean;
    progress?: UndoneRemovalProgress;
}

/** Delete one bounded part of the rows above the mark in one transaction. */
export function removeUndoneRows(
    db: Database,
    sessionId: string,
    previous?: UndoneRemovalProgress,
): UndoneRemovalStep {
    let step: UndoneRemovalStep = { done: true, progress: previous };
    let transactionStartedAt = 0;
    db.transaction(() => {
        transactionStartedAt = performance.now();
        const boundary = getUndoneIndexBoundary(db, sessionId);
        if (boundary === null) return;
        // A second undo can lower the mark. Its rows may lie behind the old position.
        const progress: UndoneRemovalProgress =
            previous?.boundary === boundary
                ? { ...previous }
                : {
                      boundary,
                      stage: "unmapped",
                      unmappedRowid: 0,
                      skipKey: messageIndexSkipKeyRange(sessionId)[0],
                      removed: previous?.removed ?? 0,
                  };
        step = { done: false, progress };
        if (progress.stage === "unmapped") {
            if (!removeUnmappedRows(db, sessionId, progress)) return;
            progress.stage = "rows";
        }
        if (progress.stage === "rows") {
            if (!removeMappedRows(db, sessionId, progress)) return;
            progress.stage = "keys";
        }
        if (!removeSkipKeys(db, sessionId, progress)) return;
        if (!removeCompressionDepth(db, sessionId, boundary)) return;
        finishRemoval(db, sessionId, boundary);
        step.done = true;
    }).immediate();
    logSlowWriteTransaction("message_index_undo", transactionStartedAt);
    return step;
}

function ftsRowBytes(db: Database, rowid: number): number {
    const row = db
        .prepare(
            "SELECT length(CAST(content AS BLOB)) AS bytes FROM message_history_fts WHERE rowid = ?",
        )
        .get(rowid) as { bytes: number | null } | null | undefined;
    return row?.bytes ?? 0;
}

/**
 * FTS rows written before the rowid map existed can only be found by reading the
 * part of the table the map backfill has not reached. Each step reads one page
 * of it, so the number of steps grows with that part and not with the undo.
 */
function removeUnmappedRows(
    db: Database,
    sessionId: string,
    progress: UndoneRemovalProgress,
): boolean {
    const backfill = getMessageFtsRowidMapBackfillProgress(db);
    if (backfill.completed) return true;
    const rows = db
        .prepare(
            `SELECT rowid AS ftsRowid, session_id AS sessionId, message_ordinal AS ordinal
             FROM message_history_fts WHERE rowid > ? ORDER BY rowid LIMIT ?`,
        )
        .all(Math.max(progress.unmappedRowid, backfill.watermarkRowid), MAX_STEP_ROWS) as Array<{
        ftsRowid: number;
        sessionId: string;
        ordinal: number | string;
    }>;
    let bytes = 0;
    for (const row of rows) {
        progress.unmappedRowid = row.ftsRowid;
        if (row.sessionId !== sessionId || Number(row.ordinal) <= progress.boundary) continue;
        bytes += ftsRowBytes(db, row.ftsRowid);
        db.prepare("DELETE FROM message_history_fts WHERE rowid = ?").run(row.ftsRowid);
        // Rows written since the map exists have an entry already. It must not outlive
        // the row: SQLite gives the rowid to the next message, also of another chat.
        db.prepare(
            `DELETE FROM message_fts_rowid_map
             WHERE session_id = ? AND message_ordinal = ? AND fts_rowid = ?`,
        ).run(sessionId, Number(row.ordinal), row.ftsRowid);
        if (bytes >= MAX_STEP_BYTES) return false;
    }
    return rows.length < MAX_STEP_ROWS;
}

function removeMappedRows(
    db: Database,
    sessionId: string,
    progress: UndoneRemovalProgress,
): boolean {
    const mapped = db
        .prepare(
            `SELECT message_ordinal AS ordinal, fts_rowid AS ftsRowid FROM message_fts_rowid_map
             WHERE session_id = ? AND message_ordinal > ? ORDER BY message_ordinal LIMIT ?`,
        )
        .all(sessionId, progress.boundary, MAX_STEP_ROWS) as Array<{
        ordinal: number;
        ftsRowid: number;
    }>;
    const sources = db
        .prepare(
            `SELECT message_ordinal AS ordinal FROM message_history_source
             WHERE session_id = ? AND message_ordinal > ? ORDER BY message_ordinal LIMIT ?`,
        )
        .all(sessionId, progress.boundary, MAX_STEP_ROWS) as Array<{ ordinal: number }>;
    // A full page may continue at the next ordinal, so stop where the shorter one ends.
    let through = Number.MAX_SAFE_INTEGER;
    for (const page of [mapped, sources])
        if (page.length === MAX_STEP_ROWS) through = Math.min(through, page.at(-1)?.ordinal ?? 0);
    let bytes = 0;
    for (const row of mapped) {
        if (row.ordinal >= through) break;
        bytes += ftsRowBytes(db, row.ftsRowid);
        if (bytes >= MAX_STEP_BYTES) through = row.ordinal;
    }
    progress.removed += sources.filter((source) => source.ordinal <= through).length;
    deleteIndexedOrdinalRange(db, sessionId, progress.boundary + 1, through);
    return through === Number.MAX_SAFE_INTEGER;
}

/**
 * A skip key names its ordinal itself. Its message may have no source row, when the
 * indexing of a large message stopped half way.
 */
function removeSkipKeys(db: Database, sessionId: string, progress: UndoneRemovalProgress): boolean {
    const keys = db
        .prepare(
            "SELECT key, value FROM schema_migrations_meta WHERE key > ? AND key < ? ORDER BY key LIMIT ?",
        )
        .all(progress.skipKey, messageIndexSkipKeyRange(sessionId)[1], MAX_STEP_ROWS) as Array<{
        key: string;
        value: string;
    }>;
    for (const row of keys) {
        progress.skipKey = row.key;
        if ((JSON.parse(row.value) as { ordinal: number }).ordinal > progress.boundary)
            db.prepare("DELETE FROM schema_migrations_meta WHERE key = ?").run(row.key);
    }
    return keys.length < MAX_STEP_ROWS;
}

function removeCompressionDepth(db: Database, sessionId: string, boundary: number): boolean {
    const rows = db
        .prepare(
            `SELECT message_ordinal AS ordinal FROM compression_depth
             WHERE session_id = ? AND message_ordinal > ? ORDER BY message_ordinal LIMIT ?`,
        )
        .all(sessionId, boundary, MAX_STEP_ROWS) as Array<{ ordinal: number }>;
    const last = rows.at(-1);
    if (last) clearCompressionDepthRange(db, sessionId, boundary + 1, last.ordinal);
    return rows.length < MAX_STEP_ROWS;
}

function finishRemoval(db: Database, sessionId: string, boundary: number): void {
    db.prepare("DELETE FROM schema_migrations_meta WHERE key = ?").run(
        messageIndexUndoneKey(sessionId),
    );
    if (boundary === 0) {
        db.prepare("DELETE FROM message_history_index WHERE session_id = ?").run(sessionId);
        return;
    }
    // A host running an older version ignores the mark and may have indexed new
    // messages above it meanwhile. Those rows are gone too, so index them again.
    db.prepare(
        `UPDATE message_history_index
         SET last_indexed_ordinal = MIN(last_indexed_ordinal, ?),
             dirty_floor_ordinal = CASE WHEN dirty_floor_ordinal BETWEEN 1 AND ?
                 THEN dirty_floor_ordinal ELSE 0 END
         WHERE session_id = ?`,
    ).run(boundary, boundary, sessionId);
}
