import { createHash } from "node:crypto";
import {
    cleanUserText,
    extractTexts,
    hasMeaningfulUserText,
} from "../../hooks/magic-context/read-session-chunk";
import type { RawMessage } from "../../hooks/magic-context/read-session-raw";
import { getHarness } from "../../shared/harness";
import { removeTaskNotifications } from "../../shared/search-text";
import type { Database, Statement as PreparedStatement } from "../../shared/sqlite";
import { removeSystemReminders } from "../../shared/system-directive";
import { logSlowWriteTransaction } from "../../shared/write-transaction-timing";
import { clearCompressionDepth } from "./compression-depth-storage";
import {
    deleteUnmappedMessageFtsRows,
    messageFtsOrdinalRangeIsMapped,
    recordIndexedMessageTime,
    recordMessageFtsRowid,
} from "./message-fts-rowid-map";

interface MessageHistoryIndexRow {
    last_indexed_ordinal?: number;
    dirty_floor_ordinal?: number;
}

interface MessageHistorySourceRow {
    message_ordinal?: number;
    source_version?: string;
    normalized_content_hash?: string;
    role?: string;
}

const lastIndexedStatements = new WeakMap<Database, PreparedStatement>();
const insertMessageStatements = new WeakMap<Database, PreparedStatement>();
const upsertProgressStatements = new WeakMap<Database, PreparedStatement>();
const upsertDirtyFloorStatements = new WeakMap<Database, PreparedStatement>();
const deleteFtsStatements = new WeakMap<Database, PreparedStatement>();
const deleteFtsRangeStatements = new WeakMap<Database, PreparedStatement>();
const deleteIndexStatements = new WeakMap<Database, PreparedStatement>();
const storedTextStatements = new WeakMap<Database, PreparedStatement>();
const storedBytesStatements = new WeakMap<Database, PreparedStatement>();
const getMessageSourceStatements = new WeakMap<Database, PreparedStatement>();
const upsertMessageSourceStatements = new WeakMap<Database, PreparedStatement>();
const deleteMessageSourceStatements = new WeakMap<Database, PreparedStatement>();
const deleteMessageSourceRangeStatements = new WeakMap<Database, PreparedStatement>();
const deleteMessageFtsStatements = new WeakMap<Database, PreparedStatement>();
const deleteFtsMapStatements = new WeakMap<Database, PreparedStatement>();
const deleteFtsMapRangeStatements = new WeakMap<Database, PreparedStatement>();
const deleteMessageFtsMapStatements = new WeakMap<Database, PreparedStatement>();
/** Large documents are source-accounted but omitted from FTS to bound tokenization under the writer. */
export const MESSAGE_INDEX_MAX_FTS_BYTES = 64 * 1024;
const skipStatements = new WeakMap<Database, Map<string, PreparedStatement>>();
function skipStatement(db: Database, sql: string): PreparedStatement {
    const statements = skipStatements.get(db) ?? new Map<string, PreparedStatement>();
    skipStatements.set(db, statements);
    let statement = statements.get(sql);
    if (!statement) {
        statement = db.prepare(sql);
        statements.set(sql, statement);
    }
    return statement;
}
export const messageIndexSkipKey = (sessionId: string, messageId: string) =>
    `message_index_skip:${JSON.stringify([sessionId, messageId])}`;
/** Bounds of every skip key of one session: the first is exclusive below, the second above. */
export function messageIndexSkipKeyRange(sessionId: string): [string, string] {
    const session = `message_index_skip:${JSON.stringify([sessionId]).slice(0, -1)}`;
    // A comma separates the session from the message id, and "-" is the next character.
    return [`${session},`, `${session}-`];
}
export function deleteMessageIndexSkips(db: Database, sessionId: string, messageId?: string): void {
    if (messageId !== undefined) {
        skipStatement(db, "DELETE FROM schema_migrations_meta WHERE key=?").run(
            messageIndexSkipKey(sessionId, messageId),
        );
    } else {
        skipStatement(db, "DELETE FROM schema_migrations_meta WHERE key>? AND key<?").run(
            ...messageIndexSkipKeyRange(sessionId),
        );
    }
}

export const messageIndexUndoneKey = (sessionId: string) => `message_index_undone:${sessionId}`;

/**
 * The last ordinal that survived an undo whose rows are still being deleted, or
 * null when no such deletion is pending. Rows above it belong to messages the
 * host no longer has: searches must not return them, and nothing may be indexed
 * until they are gone, because a new message takes over the ordinal of an
 * undone one. The mark is stored, so it holds in every process and after a crash.
 *
 * The dirty floor cannot say this. A failed edit sets it too, and rows above
 * that floor are still valid search results.
 */
export function getUndoneIndexBoundary(db: Database, sessionId: string): number | null {
    const row = skipStatement(db, "SELECT value FROM schema_migrations_meta WHERE key=?").get(
        messageIndexUndoneKey(sessionId),
    ) as { value: string } | null | undefined;
    return row ? Number(row.value) : null;
}

function normalizeIndexText(text: string): string {
    return text.replace(/\s+/g, " ").trim();
}

function getLastIndexedStatement(db: Database): PreparedStatement {
    let stmt = lastIndexedStatements.get(db);
    if (!stmt) {
        stmt = db.prepare(
            "SELECT last_indexed_ordinal, dirty_floor_ordinal FROM message_history_index WHERE session_id = ?",
        );
        lastIndexedStatements.set(db, stmt);
    }
    return stmt;
}

function getInsertMessageStatement(db: Database): PreparedStatement {
    let stmt = insertMessageStatements.get(db);
    if (!stmt) {
        stmt = db.prepare(
            "INSERT INTO message_history_fts (session_id, message_ordinal, message_id, role, content) VALUES (?, ?, ?, ?, ?)",
        );
        insertMessageStatements.set(db, stmt);
    }
    return stmt;
}

function getUpsertProgressStatement(db: Database): PreparedStatement {
    let stmt = upsertProgressStatements.get(db);
    if (!stmt) {
        stmt = db.prepare(
            "INSERT INTO message_history_index (session_id, last_indexed_ordinal, dirty_floor_ordinal, updated_at, harness) VALUES (?, ?, ?, ?, ?) ON CONFLICT(session_id) DO UPDATE SET last_indexed_ordinal = excluded.last_indexed_ordinal, dirty_floor_ordinal = excluded.dirty_floor_ordinal, updated_at = excluded.updated_at",
        );
        upsertProgressStatements.set(db, stmt);
    }
    return stmt;
}

function getUpsertDirtyFloorStatement(db: Database): PreparedStatement {
    let stmt = upsertDirtyFloorStatements.get(db);
    if (!stmt) {
        stmt = db.prepare(
            "INSERT INTO message_history_index (session_id, last_indexed_ordinal, dirty_floor_ordinal, updated_at, harness) VALUES (?, ?, ?, ?, ?) ON CONFLICT(session_id) DO UPDATE SET last_indexed_ordinal = MAX(message_history_index.last_indexed_ordinal, excluded.last_indexed_ordinal), dirty_floor_ordinal = CASE WHEN message_history_index.dirty_floor_ordinal <= 0 THEN excluded.dirty_floor_ordinal WHEN excluded.dirty_floor_ordinal <= 0 THEN message_history_index.dirty_floor_ordinal ELSE MIN(message_history_index.dirty_floor_ordinal, excluded.dirty_floor_ordinal) END, updated_at = excluded.updated_at",
        );
        upsertDirtyFloorStatements.set(db, stmt);
    }
    return stmt;
}

function getDeleteFtsStatement(db: Database): PreparedStatement {
    let stmt = deleteFtsStatements.get(db);
    if (!stmt) {
        stmt = db.prepare(
            `DELETE FROM message_history_fts
             WHERE rowid IN (
                 SELECT fts_rowid FROM message_fts_rowid_map WHERE session_id = ?
             )`,
        );
        deleteFtsStatements.set(db, stmt);
    }
    return stmt;
}

function getDeleteFtsRangeStatement(db: Database): PreparedStatement {
    let stmt = deleteFtsRangeStatements.get(db);
    if (!stmt) {
        stmt = db.prepare(
            `DELETE FROM message_history_fts
             WHERE rowid IN (
                 SELECT fts_rowid
                 FROM message_fts_rowid_map
                 WHERE session_id = ? AND message_ordinal BETWEEN ? AND ?
             )`,
        );
        deleteFtsRangeStatements.set(db, stmt);
    }
    return stmt;
}

function getDeleteIndexStatement(db: Database): PreparedStatement {
    let stmt = deleteIndexStatements.get(db);
    if (!stmt) {
        stmt = db.prepare("DELETE FROM message_history_index WHERE session_id = ?");
        deleteIndexStatements.set(db, stmt);
    }
    return stmt;
}

function getStoredTextStatement(db: Database): PreparedStatement {
    let stmt = storedTextStatements.get(db);
    if (!stmt) {
        stmt = db.prepare(
            `SELECT 1 AS found FROM message_history_fts
             WHERE rowid = (
                 SELECT fts_rowid FROM message_fts_rowid_map
                 WHERE session_id = ? AND message_ordinal = ?
             ) AND message_id = ? AND role = ? AND content = ?`,
        );
        storedTextStatements.set(db, stmt);
    }
    return stmt;
}

function getStoredBytesStatement(db: Database): PreparedStatement {
    let stmt = storedBytesStatements.get(db);
    if (!stmt) {
        stmt = db.prepare(
            `SELECT coalesce(sum(length(CAST(content AS BLOB))),0) AS bytes
             FROM message_history_fts WHERE rowid IN (
                 SELECT fts_rowid FROM message_fts_rowid_map
                 WHERE session_id = ? AND message_ordinal BETWEEN ? AND ?
             )`,
        );
        storedBytesStatements.set(db, stmt);
    }
    return stmt;
}

function getMessageSourceStatement(db: Database): PreparedStatement {
    let stmt = getMessageSourceStatements.get(db);
    if (!stmt) {
        stmt = db.prepare(
            "SELECT message_ordinal, source_version, normalized_content_hash, role FROM message_history_source WHERE session_id = ? AND message_id = ?",
        );
        getMessageSourceStatements.set(db, stmt);
    }
    return stmt;
}

function getUpsertMessageSourceStatement(db: Database): PreparedStatement {
    let stmt = upsertMessageSourceStatements.get(db);
    if (!stmt) {
        stmt = db.prepare(
            `INSERT INTO message_history_source (
                 session_id, message_id, message_ordinal, source_version,
                 normalized_content_hash, role, harness, updated_at
             ) VALUES (?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT(session_id, message_id) DO UPDATE SET
                 message_ordinal = excluded.message_ordinal,
                 source_version = excluded.source_version,
                 normalized_content_hash = excluded.normalized_content_hash,
                 role = excluded.role,
                 harness = excluded.harness,
                 updated_at = excluded.updated_at`,
        );
        upsertMessageSourceStatements.set(db, stmt);
    }
    return stmt;
}

function getDeleteMessageSourceStatement(db: Database): PreparedStatement {
    let stmt = deleteMessageSourceStatements.get(db);
    if (!stmt) {
        stmt = db.prepare("DELETE FROM message_history_source WHERE session_id = ?");
        deleteMessageSourceStatements.set(db, stmt);
    }
    return stmt;
}

function getDeleteMessageSourceRangeStatement(db: Database): PreparedStatement {
    let stmt = deleteMessageSourceRangeStatements.get(db);
    if (!stmt) {
        stmt = db.prepare(
            "DELETE FROM message_history_source WHERE session_id = ? AND message_ordinal BETWEEN ? AND ?",
        );
        deleteMessageSourceRangeStatements.set(db, stmt);
    }
    return stmt;
}

function getDeleteMessageFtsStatement(db: Database): PreparedStatement {
    let stmt = deleteMessageFtsStatements.get(db);
    if (!stmt) {
        stmt = db.prepare(
            `DELETE FROM message_history_fts
             WHERE rowid IN (
                 SELECT map.fts_rowid
                 FROM message_history_source AS source
                 JOIN message_fts_rowid_map AS map
                   ON map.session_id = source.session_id
                  AND map.message_ordinal = source.message_ordinal
                 WHERE source.session_id = ? AND source.message_id = ?
             )`,
        );
        deleteMessageFtsStatements.set(db, stmt);
    }
    return stmt;
}

function getDeleteFtsMapStatement(db: Database): PreparedStatement {
    let stmt = deleteFtsMapStatements.get(db);
    if (!stmt) {
        stmt = db.prepare("DELETE FROM message_fts_rowid_map WHERE session_id = ?");
        deleteFtsMapStatements.set(db, stmt);
    }
    return stmt;
}

function getDeleteFtsMapRangeStatement(db: Database): PreparedStatement {
    let stmt = deleteFtsMapRangeStatements.get(db);
    if (!stmt) {
        stmt = db.prepare(
            "DELETE FROM message_fts_rowid_map WHERE session_id = ? AND message_ordinal BETWEEN ? AND ?",
        );
        deleteFtsMapRangeStatements.set(db, stmt);
    }
    return stmt;
}

function getDeleteMessageFtsMapStatement(db: Database): PreparedStatement {
    let stmt = deleteMessageFtsMapStatements.get(db);
    if (!stmt) {
        stmt = db.prepare(
            `DELETE FROM message_fts_rowid_map
             WHERE session_id = ?
               AND message_ordinal = (
                   SELECT message_ordinal
                   FROM message_history_source
                   WHERE session_id = ? AND message_id = ?
               )`,
        );
        deleteMessageFtsMapStatements.set(db, stmt);
    }
    return stmt;
}

function insertMessageFtsRow(
    db: Database,
    sessionId: string,
    messageOrdinal: number,
    messageId: string,
    role: string,
    content: string,
    messageTimeMs: number | null | undefined,
): void {
    const result = getInsertMessageStatement(db).run(
        sessionId,
        messageOrdinal,
        messageId,
        role,
        content,
    ) as { lastInsertRowid: number | bigint };
    recordMessageFtsRowid(
        db,
        sessionId,
        messageOrdinal,
        result.lastInsertRowid,
        messageTimeMs ?? null,
    );
}

export function normalizeSourceVersion(version: RawMessage["version"]): string {
    if (typeof version === "number") return `number:${version}`;
    if (typeof version === "string") return `string:${version}`;
    return "null";
}

/**
 * The form in which live indexing stored a version before it used the same form as
 * reconciliation. Such rows are still current, so nothing has to rewrite them.
 */
const legacySourceVersion = (version: string) =>
    version === "null" ? "" : version.slice(version.indexOf(":") + 1);

/**
 * Everything the search index keeps from one message. A caller that has to hold
 * a whole session's worth of index input keeps these instead of the messages:
 * the indexable text is a small fraction of a message's parts.
 */
export interface MessageIndexSource {
    id: string;
    ordinal: number;
    role: string;
    createdAt: number | null | undefined;
    sourceVersion: string;
    contentHash: string;
    content: string;
    /** Original byte mass when a worker deliberately omits an oversized FTS body. */
    ftsSkippedBytes?: number;
}

export function toMessageIndexSource(message: RawMessage): MessageIndexSource {
    const content = getIndexableContent(message.role, message.parts);
    return {
        id: message.id,
        ordinal: message.ordinal,
        role: message.role,
        createdAt: message.createdAt,
        sourceVersion: normalizeSourceVersion(message.version),
        contentHash: createHash("sha256").update(content).digest("hex"),
        content,
    };
}

function getMessageSourceSnapshot(message: RawMessage): MessageIndexSource {
    return toMessageIndexSource(message);
}

export function getMessageIndexSourceIdentity(message: RawMessage): string {
    const source = getMessageSourceSnapshot(message);
    return JSON.stringify([
        source.ordinal,
        source.sourceVersion,
        source.contentHash,
        source.role,
        message.createdAt ?? null,
    ]);
}

export function isMessageIndexSourceCurrent(
    db: Database,
    sessionId: string,
    message: RawMessage,
): boolean {
    const source = getMessageSourceSnapshot(message);
    return isIndexSourceCurrent(db, sessionId, source);
}

function isIndexSourceCurrent(
    db: Database,
    sessionId: string,
    source: MessageIndexSource,
): boolean {
    const row = getMessageSourceStatement(db).get(
        sessionId,
        source.id,
    ) as MessageHistorySourceRow | null;
    return (
        row?.message_ordinal === source.ordinal &&
        (row.source_version === source.sourceVersion ||
            row.source_version === legacySourceVersion(source.sourceVersion)) &&
        row.normalized_content_hash === source.contentHash &&
        row.role === source.role
    );
}

function writeMessageSource(
    db: Database,
    sessionId: string,
    source: MessageIndexSource,
    now: number,
): string {
    getUpsertMessageSourceStatement(db).run(
        sessionId,
        source.id,
        source.ordinal,
        source.sourceVersion,
        source.contentHash,
        source.role,
        getHarness(),
        now,
    );
    const bytes = Buffer.byteLength(source.content);
    if (source.ftsSkippedBytes !== undefined || bytes > MESSAGE_INDEX_MAX_FTS_BYTES) {
        skipStatement(
            db,
            "INSERT INTO schema_migrations_meta(key,value) VALUES (?,?) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        ).run(
            messageIndexSkipKey(sessionId, source.id),
            JSON.stringify({
                reason: "oversized",
                bytes: source.ftsSkippedBytes ?? bytes,
                contentHash: source.contentHash,
                ordinal: source.ordinal,
                complete: true,
            }),
        );
        return "";
    }
    skipStatement(db, "DELETE FROM schema_migrations_meta WHERE key=?").run(
        messageIndexSkipKey(sessionId, source.id),
    );
    return source.content;
}

export function getLastIndexedOrdinal(db: Database, sessionId: string): number {
    const row = getLastIndexedStatement(db).get(sessionId) as MessageHistoryIndexRow | null;
    return typeof row?.last_indexed_ordinal === "number" ? row.last_indexed_ordinal : 0;
}

/**
 * Cheap IDF-lite denominator derived from the session's primary-keyed index
 * tracker. Message ordinals are contiguous through the watermark, so the small
 * approximation error from non-indexable rows is preferable to scanning the
 * global FTS row store for an exact count.
 */
export function getIndexedMessageCorpusSize(
    db: Database,
    sessionId: string,
    maxOrdinal: number | null,
): number {
    const watermark = getLastIndexedOrdinal(db, sessionId);
    return maxOrdinal === null ? watermark : Math.min(watermark, Math.max(0, maxOrdinal));
}

export function getDirtyIndexFloor(db: Database, sessionId: string): number | null {
    const row = getLastIndexedStatement(db).get(sessionId) as MessageHistoryIndexRow | null;
    return typeof row?.dirty_floor_ordinal === "number" && row.dirty_floor_ordinal > 0
        ? row.dirty_floor_ordinal
        : null;
}

/**
 * Persist the earliest ordinal that an incremental write could leave missing.
 * Callers set this before the FTS transaction so a crash or write failure leaves
 * a durable reconciliation floor instead of an uncovered watermark.
 */
export function markMessageIndexDirty(db: Database, sessionId: string, floorOrdinal: number): void {
    const dirtyFloor = Math.max(1, Math.floor(floorOrdinal));
    getUpsertDirtyFloorStatement(db).run(
        sessionId,
        getLastIndexedOrdinal(db, sessionId),
        dirtyFloor,
        Date.now(),
        getHarness(),
    );
}

const isIndexableRole = (role: string) => role === "user" || role === "assistant";

/**
 * Whether the FTS row at the source's position already holds exactly its text. It
 * reads the row itself: the stored content hash describes the last source written
 * at this position, which older versions recorded without replacing the row.
 */
function holdsSourceText(db: Database, sessionId: string, source: MessageIndexSource): boolean {
    return (
        source.content.length > 0 &&
        isIndexableRole(source.role) &&
        Boolean(
            getStoredTextStatement(db).get(
                sessionId,
                source.ordinal,
                source.id,
                source.role,
                source.content,
            ),
        )
    );
}

function getStoredBytes(db: Database, sessionId: string, from: number, through: number): number {
    return (getStoredBytesStatement(db).get(sessionId, from, through) as { bytes: number }).bytes;
}

/**
 * A slot without an id stands for a message the host's history no longer reaches.
 * It says nothing about that message's text, so the row it had stays searchable.
 */
const isUnreachableSlot = (source: MessageIndexSource) => source.id === "";

/** Bytes of old text that indexing this source deletes from the FTS table. */
export function getReplacedTextBytes(
    db: Database,
    sessionId: string,
    source: MessageIndexSource,
): number {
    if (isUnreachableSlot(source) || holdsSourceText(db, sessionId, source)) return 0;
    return getStoredBytes(db, sessionId, source.ordinal, source.ordinal);
}

/**
 * Index one message behind the watermark. Its position can still have a row: a
 * repair moves the watermark back, and the rows above it stay searchable until
 * they are passed again. Another edit up there may have failed unrecorded, because
 * only the lowest failed position is stored, so a row with a different text is
 * replaced here, or deleted when the message has no text to index any more.
 */
function indexNextMessage(
    db: Database,
    sessionId: string,
    source: MessageIndexSource,
    now: number,
): boolean {
    const content = writeMessageSource(db, sessionId, source, now);
    if (isUnreachableSlot(source) || holdsSourceText(db, sessionId, { ...source, content }))
        return false;
    if (getStoredBytes(db, sessionId, source.ordinal, source.ordinal) > 0) {
        getDeleteFtsRangeStatement(db).run(sessionId, source.ordinal, source.ordinal);
        getDeleteFtsMapRangeStatement(db).run(sessionId, source.ordinal, source.ordinal);
    }
    if (content.length === 0 || !isIndexableRole(source.role)) return false;
    insertMessageFtsRow(
        db,
        sessionId,
        source.ordinal,
        source.id,
        source.role,
        content,
        source.createdAt,
    );
    return true;
}

function setIndexProgress(
    db: Database,
    sessionId: string,
    watermark: number,
    dirtyFloor: number | null,
    now: number,
): void {
    getUpsertProgressStatement(db).run(
        sessionId,
        Math.max(0, Math.floor(watermark)),
        dirtyFloor ?? 0,
        now,
        getHarness(),
    );
}

export function getMessageIndexReconciliationStartOrdinal(db: Database, sessionId: string): number {
    const watermark = getLastIndexedOrdinal(db, sessionId);
    const dirtyFloor = getDirtyIndexFloor(db, sessionId);
    return dirtyFloor === null ? watermark : Math.min(watermark, dirtyFloor - 1);
}

export function isMessageIndexReconciledThrough(
    db: Database,
    sessionId: string,
    finalWatermark: number,
): boolean {
    const dirtyFloor = getDirtyIndexFloor(db, sessionId);
    return getLastIndexedOrdinal(db, sessionId) >= finalWatermark && dirtyFloor === null;
}

/**
 * Drop every indexed document, its rowid mapping, the progress watermark and the
 * derived compression depth for one session. The work grows with the session, so
 * a host thread that serves turns must not call it for an undo; see
 * `message-index-undo.ts`. The caller must already hold a
 * transaction; use `clearIndexedMessages` when it does not.
 */
export function clearIndexedMessagesInTransaction(db: Database, sessionId: string): void {
    deleteMessageIndexSkips(db, sessionId);
    skipStatement(db, "DELETE FROM schema_migrations_meta WHERE key=?").run(
        messageIndexUndoneKey(sessionId),
    );
    getDeleteFtsStatement(db).run(sessionId);
    deleteUnmappedMessageFtsRows(db, [sessionId]);
    getDeleteFtsMapStatement(db).run(sessionId);
    getDeleteMessageSourceStatement(db).run(sessionId);
    getDeleteIndexStatement(db).run(sessionId);
    clearCompressionDepth(db, sessionId);
}

/** Delete the index rows of one ordinal range, both ends included, in the caller's transaction. */
export function deleteIndexedOrdinalRange(
    db: Database,
    sessionId: string,
    from: number,
    through: number,
): void {
    getDeleteFtsRangeStatement(db).run(sessionId, from, through);
    getDeleteFtsMapRangeStatement(db).run(sessionId, from, through);
    getDeleteMessageSourceRangeStatement(db).run(sessionId, from, through);
}

export function clearIndexedMessages(db: Database, sessionId: string): void {
    let transactionStartedAt = 0;
    db.transaction(() => {
        transactionStartedAt = performance.now();
        clearIndexedMessagesInTransaction(db, sessionId);
    }).immediate();
    logSlowWriteTransaction("message_index_clear", transactionStartedAt);
}

export function getIndexableContent(role: string, parts: unknown[]): string {
    if (role === "user") {
        if (!hasMeaningfulUserText(parts)) {
            return "";
        }

        return extractTexts(parts)
            .map(removeTaskNotifications)
            .map(cleanUserText)
            .map(normalizeIndexText)
            .filter((text) => text.length > 0)
            .join(" / ");
    }

    if (role === "assistant") {
        return extractTexts(parts)
            .map(removeTaskNotifications)
            .map(removeSystemReminders)
            .map(normalizeIndexText)
            .filter((text) => text.length > 0)
            .join(" / ");
    }

    return "";
}

function indexSingleMessageInTransaction(
    db: Database,
    sessionId: string,
    message: RawMessage,
    now: number,
    dirtyFloorBeforeAttempt: number | null,
    source: MessageIndexSource,
): boolean {
    const undoneAfter = getUndoneIndexBoundary(db, sessionId);
    if (undoneAfter !== null && message.ordinal > undoneAfter) return false;
    const currentWatermark = getLastIndexedOrdinal(db, sessionId);
    const dirtyFloor = getDirtyIndexFloor(db, sessionId);

    if (message.ordinal <= currentWatermark) {
        if (isIndexSourceCurrent(db, sessionId, source)) {
            recordIndexedMessageTime(db, sessionId, message.ordinal, message.createdAt);
            return false;
        }
        // Replacing before the legacy row is mapped would insert the revision while
        // leaving the old FTS document unreachable by rowid. The dirty marker keeps
        // the revision queued until the bounded map backfill reaches this ordinal.
        if (!messageFtsOrdinalRangeIsMapped(db, sessionId, message.ordinal, message.ordinal)) {
            return false;
        }

        // A covered ordinal is a same-ID edit/redaction. Replace that one FTS
        // document without moving the contiguous watermark.
        getDeleteMessageFtsStatement(db).run(sessionId, message.id);
        getDeleteMessageFtsMapStatement(db).run(sessionId, sessionId, message.id);
        const content = writeMessageSource(db, sessionId, source, now);
        if (content.length > 0 && (message.role === "user" || message.role === "assistant")) {
            insertMessageFtsRow(
                db,
                sessionId,
                message.ordinal,
                message.id,
                message.role,
                content,
                message.createdAt,
            );
        }
        // A floor at this ordinal means an earlier attempt failed. The floor keeps only
        // the lowest failed position, so a later message may have failed as well: move
        // the floor on instead of clearing it, unless nothing indexed lies behind it.
        const nextDirtyFloor = message.ordinal < currentWatermark ? message.ordinal + 1 : null;
        setIndexProgress(
            db,
            sessionId,
            currentWatermark,
            dirtyFloorBeforeAttempt === message.ordinal ? nextDirtyFloor : dirtyFloorBeforeAttempt,
            now,
        );
        return true;
    }

    // A live event may only extend the already-covered prefix by one ordinal.
    // Out-of-order events leave their earliest missing ordinal dirty for the
    // paged reconciler instead of moving the watermark across a hole.
    if (
        message.ordinal !== currentWatermark + 1 ||
        (dirtyFloor !== null && dirtyFloor !== message.ordinal)
    ) {
        return false;
    }

    const inserted = indexNextMessage(db, sessionId, source, now);

    setIndexProgress(
        db,
        sessionId,
        message.ordinal,
        dirtyFloorBeforeAttempt === message.ordinal ? null : dirtyFloorBeforeAttempt,
        now,
    );
    return inserted;
}

export function indexSingleMessage(
    db: Database,
    sessionId: string,
    message: RawMessage,
    shouldCommit: () => boolean = () => true,
    preparedSource?: MessageIndexSource,
): boolean {
    if (!shouldCommit()) return false;
    // Normalization and hashing never belong inside a SQLite write transaction.
    const source = preparedSource ?? getMessageSourceSnapshot(message);
    const currentWatermark = getLastIndexedOrdinal(db, sessionId);
    if (message.ordinal <= currentWatermark && isIndexSourceCurrent(db, sessionId, source)) {
        recordIndexedMessageTime(db, sessionId, message.ordinal, message.createdAt);
        return false;
    }
    const dirtyFloorBeforeAttempt = getDirtyIndexFloor(db, sessionId);

    // Persist the reconciliation floor before the replacement transaction. If
    // DELETE/INSERT or COMMIT fails, the next reconciliation rebuilds this
    // ordinal from the authoritative source instead of trusting stale FTS bytes.
    markMessageIndexDirty(db, sessionId, Math.min(message.ordinal, currentWatermark + 1));

    // BEGIN IMMEDIATE (not a deferred db.transaction): message_history_fts is a
    // plain FTS5 table with NO UNIQUE constraint, and the dedup is checked inside
    // the body. Taking the writer lock up front serializes concurrent terminal
    // updates so the second transaction sees the first transaction's source state.
    db.exec("BEGIN IMMEDIATE");
    const transactionStartedAt = performance.now();
    let committed = false;
    try {
        const result = indexSingleMessageInTransaction(
            db,
            sessionId,
            message,
            Date.now(),
            dirtyFloorBeforeAttempt,
            source,
        );
        if (!shouldCommit()) return false;
        db.exec("COMMIT");
        committed = true;
        logSlowWriteTransaction("message_index_incremental", transactionStartedAt);
        return result;
    } finally {
        if (!committed) {
            try {
                db.exec("ROLLBACK");
            } catch {
                // already closed by an earlier failure
            }
        }
    }
}

export function indexMessagesAfterOrdinal(
    db: Database,
    sessionId: string,
    messages: RawMessage[],
    _lastIndexedOrdinal: number,
    finalWatermark: number = messages.length,
): number {
    return indexItemsAfterOrdinal(db, sessionId, messages, finalWatermark, toMessageIndexSource);
}

/**
 * `indexMessagesAfterOrdinal` for input already reduced to index sources. The
 * slice may be any contiguous part of the session: the watermark advances over
 * the ordinals it covers and the first one it does not is left as the dirty
 * floor, so consecutive slices, each in its own transaction, rebuild a session
 * exactly as one call with every source would.
 */
export function indexSourcesAfterOrdinal(
    db: Database,
    sessionId: string,
    sources: readonly MessageIndexSource[],
    finalWatermark: number,
): number {
    return indexItemsAfterOrdinal(db, sessionId, sources, finalWatermark, (source) => source);
}

export interface MessageIndexPageFence {
    current(): boolean;
    start: number;
    dirtyFloor: number | null;
    maxBytes: number;
    onCommit?(holdMs: number): void;
    onBegin?(): void;
    onBytes?(bytes: number): void;
}

export class MessageIndexPageTooLarge extends Error {
    constructor(readonly reason: "dirty-byte-limit" | "legacy-unmapped") {
        super(reason);
    }
}

export function indexBoundedMessagePage(
    db: Database,
    sessionId: string,
    sources: readonly MessageIndexSource[],
    watermark: number,
    fence: MessageIndexPageFence,
): void {
    indexItemsAfterOrdinal(db, sessionId, sources, watermark, (source) => source, fence);
}

function indexItemsAfterOrdinal<T extends { ordinal: number }>(
    db: Database,
    sessionId: string,
    items: readonly T[],
    finalWatermark: number,
    toSource: (item: T) => MessageIndexSource,
    fence?: MessageIndexPageFence,
): number {
    const now = Date.now();
    let inserted = 0;
    const sources = new Map(items.map((item) => [item.ordinal, toSource(item)]));

    // The writer lock protects both duplicate checks and the progress row. Each
    // caller supplies only one bounded source page, so lock hold time is bounded
    // by that page rather than the full session history.
    db.exec("BEGIN IMMEDIATE");
    const transactionStartedAt = performance.now();
    let committed = false;
    try {
        if (fence && !fence.current()) return 0;
        if (getUndoneIndexBoundary(db, sessionId) !== null) return 0;
        fence?.onBegin?.();
        const currentWatermark = getLastIndexedOrdinal(db, sessionId);
        const dirtyFloor = getDirtyIndexFloor(db, sessionId);
        const effectiveWatermark =
            dirtyFloor === null
                ? currentWatermark
                : Math.min(currentWatermark, Math.max(0, dirtyFloor - 1));
        if (fence && (effectiveWatermark !== fence.start || dirtyFloor !== fence.dirtyFloor))
            return 0;

        // A dirty rewind may delete only rowid-mapped documents. Deferring keeps the
        // existing prefix intact instead of duplicating legacy rows during startup.
        // The later pages of the rewind replace rows too, so all of them must be mapped.
        if (
            dirtyFloor !== null &&
            dirtyFloor <= Math.min(currentWatermark, finalWatermark) &&
            !messageFtsOrdinalRangeIsMapped(db, sessionId, dirtyFloor, currentWatermark)
        ) {
            if (fence) throw new MessageIndexPageTooLarge("legacy-unmapped");
            db.exec("COMMIT");
            committed = true;
            logSlowWriteTransaction("message_index_reconcile", transactionStartedAt);
            return 0;
        }

        if (dirtyFloor !== null && dirtyFloor <= finalWatermark) {
            if (fence) {
                const old = getStoredBytes(db, sessionId, dirtyFloor, finalWatermark);
                let incoming = 0;
                for (const source of sources.values())
                    incoming += Buffer.byteLength(source.content);
                if (old + incoming > fence.maxBytes)
                    throw new MessageIndexPageTooLarge("dirty-byte-limit");
                fence.onBytes?.(old + incoming);
            }
            // Rebuild only the portion represented by this source snapshot. A
            // stale snapshot must never delete newer live rows beyond its end.
            deleteIndexedOrdinalRange(db, sessionId, dirtyFloor, finalWatermark);
        }

        const itemsByOrdinal = new Map<number, T>();
        for (const item of items) {
            if (item.ordinal > effectiveWatermark && item.ordinal <= finalWatermark) {
                itemsByOrdinal.set(item.ordinal, item);
            }
        }

        let coveredWatermark = effectiveWatermark;
        while (coveredWatermark < finalWatermark && itemsByOrdinal.has(coveredWatermark + 1)) {
            coveredWatermark += 1;
        }

        for (let ordinal = effectiveWatermark + 1; ordinal <= coveredWatermark; ordinal++) {
            const item = itemsByOrdinal.get(ordinal);
            if (!item) continue;

            const message = sources.get(ordinal);
            if (!message) continue;
            if (indexNextMessage(db, sessionId, message, now)) inserted += 1;
        }

        const missingFloor = coveredWatermark < finalWatermark ? coveredWatermark + 1 : null;
        const preservedFloor =
            dirtyFloor !== null && dirtyFloor > finalWatermark ? dirtyFloor : null;
        const nextDirtyFloor =
            missingFloor === null
                ? preservedFloor
                : preservedFloor === null
                  ? missingFloor
                  : Math.min(missingFloor, preservedFloor);

        // The FTS watermark advances only over contiguous source ordinals. A
        // dirty floor remains recorded until a source page actually covers it.
        setIndexProgress(db, sessionId, coveredWatermark, nextDirtyFloor, now);
        if (fence && !fence.current()) return 0;
        db.exec("COMMIT");
        committed = true;
        fence?.onCommit?.(performance.now() - transactionStartedAt);
        logSlowWriteTransaction("message_index_reconcile", transactionStartedAt);
    } finally {
        if (!committed) {
            try {
                db.exec("ROLLBACK");
            } catch {
                // already rolled back / no active transaction
            }
        }
    }
    return inserted;
}

export function ensureMessagesIndexed(
    db: Database,
    sessionId: string,
    readMessages: (sessionId: string) => RawMessage[],
): void {
    const messages = readMessages(sessionId);

    if (messages.length === 0) {
        clearIndexedMessages(db, sessionId);
        return;
    }

    let lastIndexedOrdinal = getLastIndexedOrdinal(db, sessionId);
    if (lastIndexedOrdinal > messages.length) {
        clearIndexedMessages(db, sessionId);
        lastIndexedOrdinal = 0;
    }

    if (lastIndexedOrdinal >= messages.length && getDirtyIndexFloor(db, sessionId) === null) {
        return;
    }

    indexMessagesAfterOrdinal(db, sessionId, messages, lastIndexedOrdinal, messages.length);
}
