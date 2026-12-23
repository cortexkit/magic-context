import type { RawMessage } from "../../hooks/magic-context/read-session-raw";
import type { Database } from "../../shared/sqlite";
import { logSlowWriteTransaction } from "../../shared/write-transaction-timing";
import { clearCompressionDepthRange } from "./compression-depth-storage";
import { getMessageFtsRowidMapBackfillProgress } from "./message-fts-rowid-map";
import {
    deleteIndexedOrdinalRange,
    deleteMessageIndexSkips,
    getUndoneIndexBoundary,
    messageIndexSkipKeyRange,
    messageIndexUndoneKey,
    toMessageIndexSource,
} from "./message-index";

/**
 * Undo (a host revert, a removed message, a switch to another branch) removes
 * messages from the end of the indexed history. Three separate steps keep the
 * rest of the index and never hold the writer for long:
 *
 * 1. `findKeptOrdinal` finds the last indexed message the host still has at the
 *    same position.
 * 2. `markMessagesUndone` records it. From that commit on no search returns a
 *    row above it and no writer adds one, in any process.
 * 3. `removeUndoneRows` deletes those rows in bounded transactions and drops the
 *    mark with the last of them. After an interruption, whichever process next
 *    reconciles the session continues from the mark.
 */

const MAX_STEP_ROWS = 100;
const MAX_STEP_BYTES = 256 * 1024;

export function getHighestIndexedOrdinal(db: Database, sessionId: string): number {
    const row = db
        .prepare(
            "SELECT MAX(message_ordinal) AS ordinal FROM message_history_source WHERE session_id = ?",
        )
        .get(sessionId) as { ordinal: number | null };
    return row.ordinal ?? 0;
}

function indexedMessage(db: Database, sessionId: string, messageId: string) {
    return db
        .prepare(
            `SELECT message_ordinal AS ordinal, normalized_content_hash AS contentHash
             FROM message_history_source WHERE session_id = ? AND message_id = ?`,
        )
        .get(sessionId, messageId) as { ordinal: number; contentHash: string } | null | undefined;
}

/**
 * The last ordinal up to which the index and the host hold the same messages, or
 * 0 when no common message is found.
 *
 * Host histories only ever grow at the end or lose messages, and a Pi branch is
 * a chain of parents. An equal id at one position therefore proves every
 * position before it, so the search asks for single positions: backwards from the
 * end in doubling steps, then by halving the last step.
 */
export function findKeptOrdinal(
    db: Database,
    sessionId: string,
    hostCount: number,
    isHostMessageAt: (messageId: string, ordinal: number) => boolean,
): number {
    const indexedId = db.prepare(
        `SELECT message_id AS id FROM message_history_source
         WHERE session_id = ? AND message_ordinal = ? LIMIT 1`,
    );
    const matches = (ordinal: number) => {
        const row = indexedId.get(sessionId, ordinal) as { id: string } | null | undefined;
        // Pi fills positions its branch no longer reaches with an empty id.
        return row?.id ? isHostMessageAt(row.id, ordinal) : false;
    };
    let candidate = Math.min(hostCount, getHighestIndexedOrdinal(db, sessionId));
    let different = candidate + 1;
    for (let step = 1; candidate > 0 && !matches(candidate); step *= 2) {
        different = candidate;
        candidate = Math.max(0, candidate - step);
    }
    while (different - candidate > 1) {
        const middle = candidate + Math.floor((different - candidate) / 2);
        if (matches(middle)) candidate = middle;
        else different = middle;
    }
    return candidate;
}

/**
 * Whether the indexed text of a kept message is still the host's. The last kept
 * message can lose a part of its text in an undo while it keeps its id: Pi folds
 * neighbouring tool results into one message, and a branch can start inside it.
 */
export function isKeptTextCurrent(db: Database, sessionId: string, message: RawMessage): boolean {
    return (
        indexedMessage(db, sessionId, message.id)?.contentHash ===
        toMessageIndexSource(message).contentHash
    );
}

/** Record durably that the host no longer has the messages above `kept`. */
export function markMessagesUndone(db: Database, sessionId: string, kept: number): void {
    const boundary = Math.max(0, Math.floor(kept));
    db.transaction(() => {
        const standing = getUndoneIndexBoundary(db, sessionId);
        if (standing !== null && standing <= boundary) return;
        db.prepare(
            "INSERT INTO schema_migrations_meta(key,value) VALUES (?,?) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        ).run(messageIndexUndoneKey(sessionId), String(boundary));
        // A host running an older version knows only these two columns. They make it
        // delete the undone row before it indexes a new message at the same ordinal.
        db.prepare(
            `UPDATE message_history_index
             SET last_indexed_ordinal = MIN(last_indexed_ordinal, ?),
                 dirty_floor_ordinal = CASE WHEN dirty_floor_ordinal BETWEEN 1 AND ?
                     THEN dirty_floor_ordinal ELSE ? END,
                 updated_at = ?
             WHERE session_id = ?`,
        ).run(boundary, boundary, boundary + 1, Date.now(), sessionId);
    }).immediate();
}

/**
 * Hide a message the host reported as removed, with everything after it. False
 * when the index does not know the message, so its position is unknown.
 */
export function markMessageRemoved(db: Database, sessionId: string, messageId: string): boolean {
    const ordinal = indexedMessage(db, sessionId, messageId)?.ordinal;
    if (ordinal === undefined) return false;
    const standing = getUndoneIndexBoundary(db, sessionId);
    if (standing === null || standing >= ordinal) markMessagesUndone(db, sessionId, ordinal - 1);
    return true;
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
            `SELECT message_ordinal AS ordinal, message_id AS id FROM message_history_source
             WHERE session_id = ? AND message_ordinal > ? ORDER BY message_ordinal LIMIT ?`,
        )
        .all(sessionId, progress.boundary, MAX_STEP_ROWS) as Array<{ ordinal: number; id: string }>;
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
    for (const source of sources) {
        if (source.ordinal > through) break;
        deleteMessageIndexSkips(db, sessionId, source.id);
        progress.removed += 1;
    }
    deleteIndexedOrdinalRange(db, sessionId, progress.boundary + 1, through);
    return through === Number.MAX_SAFE_INTEGER;
}

/** Skip keys whose message never got a source row: its indexing stopped half way. */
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
