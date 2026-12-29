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
    updated_at?: number;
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
const searchRowIdStatements = new WeakMap<Database, PreparedStatement>();
const sourceIdStatements = new WeakMap<Database, PreparedStatement>();
const getMessageSourceStatements = new WeakMap<Database, PreparedStatement>();
const upsertMessageSourceStatements = new WeakMap<Database, PreparedStatement>();
const deleteMessageSourceStatements = new WeakMap<Database, PreparedStatement>();
const deleteMessageSourceRangeStatements = new WeakMap<Database, PreparedStatement>();
const deleteFtsMapStatements = new WeakMap<Database, PreparedStatement>();
const deleteFtsMapRangeStatements = new WeakMap<Database, PreparedStatement>();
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

export const messageIndexUndoRevisionKey = (sessionId: string) =>
    `message_index_undo_revision:${sessionId}`;

/** Detects an undo even when there is no progress row before or after it. */
export function readMessageIndexUndoRevision(db: Database, sessionId: string): number {
    const row = skipStatement(db, "SELECT value FROM schema_migrations_meta WHERE key = ?").get(
        messageIndexUndoRevisionKey(sessionId),
    ) as { value: string } | null;
    return Number(row?.value ?? 0);
}

/** How far the one-time comparison of a chat's stored texts got; see `message-index-sweep.ts`. */
export const messageIndexSweptKey = (sessionId: string) => `message_index_swept:${sessionId}`;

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
            "SELECT last_indexed_ordinal, dirty_floor_ordinal, updated_at FROM message_history_index WHERE session_id = ?",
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
            "INSERT INTO message_history_index (session_id, last_indexed_ordinal, dirty_floor_ordinal, updated_at, harness) VALUES (?, ?, ?, ?, ?) ON CONFLICT(session_id) DO UPDATE SET last_indexed_ordinal = excluded.last_indexed_ordinal, dirty_floor_ordinal = excluded.dirty_floor_ordinal, updated_at = MAX(message_history_index.updated_at + 1, excluded.updated_at)",
        );
        upsertProgressStatements.set(db, stmt);
    }
    return stmt;
}

function getUpsertDirtyFloorStatement(db: Database): PreparedStatement {
    let stmt = upsertDirtyFloorStatements.get(db);
    if (!stmt) {
        stmt = db.prepare(
            "INSERT INTO message_history_index (session_id, last_indexed_ordinal, dirty_floor_ordinal, updated_at, harness) VALUES (?, ?, ?, ?, ?) ON CONFLICT(session_id) DO UPDATE SET last_indexed_ordinal = MAX(message_history_index.last_indexed_ordinal, excluded.last_indexed_ordinal), dirty_floor_ordinal = CASE WHEN message_history_index.dirty_floor_ordinal <= 0 THEN excluded.dirty_floor_ordinal WHEN excluded.dirty_floor_ordinal <= 0 THEN message_history_index.dirty_floor_ordinal ELSE MIN(message_history_index.dirty_floor_ordinal, excluded.dirty_floor_ordinal) END, updated_at = CASE WHEN message_history_index.updated_at = ? THEN excluded.updated_at ELSE MAX(message_history_index.updated_at, excluded.updated_at) + 1 END RETURNING updated_at AS changedAt",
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
            `SELECT length(CAST(content AS BLOB)) AS bytes
             FROM message_history_fts WHERE rowid = (
                 SELECT fts_rowid FROM message_fts_rowid_map
                 WHERE session_id = ? AND message_ordinal = ?
             )`,
        );
        storedBytesStatements.set(db, stmt);
    }
    return stmt;
}

/**
 * The id of the message that the index has at a position. Messages indexed before
 * their source was recorded are known by their search row only, and such a message
 * without a text is not known at all.
 */
export function indexedIdAt(db: Database, sessionId: string, ordinal: number): string | undefined {
    let source = sourceIdStatements.get(db);
    if (!source) {
        source = db.prepare(
            `SELECT message_id AS id FROM message_history_source
             WHERE session_id = ? AND message_ordinal = ? AND message_id != ''
             ORDER BY rowid DESC LIMIT 1`,
        );
        sourceIdStatements.set(db, source);
    }
    let row = searchRowIdStatements.get(db);
    if (!row) {
        row = db.prepare(
            `SELECT message_id AS id FROM message_history_fts
             WHERE rowid = (
                 SELECT fts_rowid FROM message_fts_rowid_map
                 WHERE session_id = ? AND message_ordinal = ?
             ) AND session_id = ?`,
        );
        searchRowIdStatements.set(db, row);
    }
    const known = (source.get(sessionId, ordinal) ?? row.get(sessionId, ordinal, sessionId)) as
        | { id: string }
        | null
        | undefined;
    return known?.id;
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
    return readIndexFloor(db, sessionId).floor;
}

/**
 * The dirty floor with the time of the last change to the session's progress row.
 * Every change raises that time by at least one, also within one millisecond. The
 * floor holds only the lowest failed position, so a second failure further up does
 * not change it; the raised time is the only sign of it.
 */
export interface IndexFloor {
    floor: number | null;
    changedAt: number;
}

export function readIndexFloor(db: Database, sessionId: string): IndexFloor {
    const row = getLastIndexedStatement(db).get(sessionId) as MessageHistoryIndexRow | null;
    const floor = row?.dirty_floor_ordinal;
    return {
        floor: typeof floor === "number" && floor > 0 ? floor : null,
        changedAt: row?.updated_at ?? 0,
    };
}

const isSameFloor = (left: IndexFloor, right: IndexFloor) =>
    left.floor === right.floor && left.changedAt === right.changedAt;

/** The floor that a write set before it began, and the one it found there. */
export interface IndexMark extends IndexFloor {
    position: number;
    before: number | null;
}

/**
 * Persist the earliest ordinal that an incremental write could leave missing.
 * Callers set this before the FTS transaction so a crash or write failure leaves
 * a durable reconciliation floor instead of an uncovered watermark.
 *
 * This is one statement and no transaction, so it is stored even when the writer lock
 * is taken again before the write. A change by another process between the read and the
 * statement shows in the returned time, and the mark then matches no floor any more.
 */
export function markMessageIndexDirty(
    db: Database,
    sessionId: string,
    floorOrdinal: number,
): IndexMark {
    const position = Math.max(1, Math.floor(floorOrdinal));
    const { floor: before, changedAt } = readIndexFloor(db, sessionId);
    const now = Math.max(changedAt + 1, Date.now());
    const stored = getUpsertDirtyFloorStatement(db).get(
        sessionId,
        getLastIndexedOrdinal(db, sessionId),
        position,
        now,
        getHarness(),
        changedAt,
    ) as { changedAt: number };
    return {
        floor: Math.min(before ?? position, position),
        changedAt: stored.changedAt === now ? now : Number.NaN,
        position,
        before,
    };
}

/** Mark a message before it is written. */
export function markMessageWrite(db: Database, sessionId: string, ordinal: number): IndexMark {
    return markMessageIndexDirty(
        db,
        sessionId,
        Math.min(ordinal, getLastIndexedOrdinal(db, sessionId) + 1),
    );
}

/**
 * The floor after a successful write takes back its own mark. A floor that somebody
 * changed after the mark stays, because it can stand for a write that failed.
 */
function floorAfterWrite(
    db: Database,
    sessionId: string,
    mark: IndexMark,
    behind: number | null,
): number | null {
    const now = readIndexFloor(db, sessionId);
    if (!isSameFloor(now, mark)) return now.floor;
    // An earlier attempt at this message failed. The floor keeps only the lowest
    // failed position, so a later message may have failed as well: move it on.
    return mark.before === mark.position ? behind : mark.before;
}

/**
 * Whether the FTS row at the source's position already holds exactly its text. It
 * reads the row itself: the stored content hash describes the last source written
 * at this position, which older versions recorded without replacing the row.
 */
function holdsSourceText(db: Database, sessionId: string, source: MessageIndexSource): boolean {
    return Boolean(
        getStoredTextStatement(db).get(
            sessionId,
            source.ordinal,
            source.id,
            source.role,
            source.content,
        ),
    );
}

function getStoredBytes(db: Database, sessionId: string, ordinal: number): number {
    const row = getStoredBytesStatement(db).get(sessionId, ordinal) as { bytes: number } | null;
    return row?.bytes ?? 0;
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
    return getStoredBytes(db, sessionId, source.ordinal);
}

/**
 * Index one message at its position, which has no other message. It can have a row of
 * this one even behind the watermark: a repair moves the watermark back, and the rows
 * above it stay searchable until they are passed again. Another edit up there may have
 * failed unrecorded, because only the lowest failed position is stored, so a row with
 * a different text is replaced here, or deleted when the message has no text to index
 * any more.
 */
export function indexMessageAtPosition(
    db: Database,
    sessionId: string,
    source: MessageIndexSource,
    now: number,
): boolean {
    const content = writeMessageSource(db, sessionId, source, now);
    if (isUnreachableSlot(source) || holdsSourceText(db, sessionId, { ...source, content }))
        return false;
    if (getStoredBytes(db, sessionId, source.ordinal) > 0)
        deleteSearchRow(db, sessionId, source.ordinal);
    // Only user and assistant messages have content to index; see getIndexableContent.
    if (content.length === 0) return false;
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

/** SQLite can give the rowid to the next message of any chat, so the map entry goes too. */
export function deleteSearchRow(db: Database, sessionId: string, ordinal: number): void {
    getDeleteFtsRangeStatement(db).run(sessionId, ordinal, ordinal);
    getDeleteFtsMapRangeStatement(db).run(sessionId, ordinal, ordinal);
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

/**
 * One live write. The index of a chat is a copy of one history, without a gap, from
 * the first message to its end. So a live write either replaces the text of the same
 * message at its position, or appends behind the end when `previousId`, the message in
 * front of it on the host, is also the last one of the index. Everything else writes
 * nothing. The dirty floor that was set before then stands for the message, and the
 * next reconciliation compares the end of the index with the host.
 */
function indexSingleMessageInTransaction(
    db: Database,
    sessionId: string,
    message: RawMessage,
    now: number,
    mark: IndexMark,
    source: MessageIndexSource,
    previousId: string | undefined,
): boolean {
    const undoneAfter = getUndoneIndexBoundary(db, sessionId);
    if (undoneAfter !== null && message.ordinal > undoneAfter) return false;
    const currentWatermark = getLastIndexedOrdinal(db, sessionId);
    const isSameMessage = indexedIdAt(db, sessionId, message.ordinal) === message.id;

    if (message.ordinal <= currentWatermark) {
        if (!isSameMessage) return false;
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

        indexMessageAtPosition(db, sessionId, source, now);
        const behind = message.ordinal < currentWatermark ? message.ordinal + 1 : null;
        setIndexProgress(
            db,
            sessionId,
            currentWatermark,
            floorAfterWrite(db, sessionId, mark, behind),
            now,
        );
        return true;
    }

    const dirtyFloor = getDirtyIndexFloor(db, sessionId);
    // A floor in front of the end stands for an old text there, not for a missing message.
    // It stays, and the run that repairs it does not hold this message up.
    const isBehindEnd =
        message.ordinal === currentWatermark + 1 &&
        (dirtyFloor === null || dirtyFloor <= message.ordinal);
    const isAppend =
        currentWatermark === 0 ||
        (previousId !== undefined && indexedIdAt(db, sessionId, currentWatermark) === previousId);
    if (!isBehindEnd || !(isSameMessage || isAppend)) return false;
    if (!isSameMessage && indexedIdAt(db, sessionId, message.ordinal) !== undefined) return false;

    const inserted = indexMessageAtPosition(db, sessionId, source, now);

    setIndexProgress(
        db,
        sessionId,
        message.ordinal,
        floorAfterWrite(db, sessionId, mark, null),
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
    placedMark?: IndexMark,
    /** The host's message directly in front, read together with this one. */
    previousId?: string,
): boolean {
    if (!shouldCommit()) return false;
    // Normalization and hashing never belong inside a SQLite write transaction.
    const source = preparedSource ?? getMessageSourceSnapshot(message);
    const currentWatermark = getLastIndexedOrdinal(db, sessionId);
    if (message.ordinal <= currentWatermark && isIndexSourceCurrent(db, sessionId, source)) {
        recordIndexedMessageTime(db, sessionId, message.ordinal, message.createdAt);
        return false;
    }

    // Persist the reconciliation floor before the replacement transaction. If
    // DELETE/INSERT or COMMIT fails, the next reconciliation rebuilds this
    // ordinal from the authoritative source instead of trusting stale FTS bytes.
    const mark = placedMark ?? markMessageWrite(db, sessionId, message.ordinal);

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
            mark,
            source,
            previousId,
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
    floorBeforeRead?: MessageIndexPageStamp,
    predecessor?: PagePredecessor,
): number {
    return indexItemsAfterOrdinal(
        db,
        sessionId,
        messages,
        finalWatermark,
        toMessageIndexSource,
        undefined,
        floorBeforeRead,
        predecessor,
    );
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
    /** The floor as it was before the page was read from the host. */
    floor: MessageIndexPageStamp;
    predecessor?: PagePredecessor;
    onCommit?(holdMs: number): void;
    onBegin?(): void;
}

type MessageIndexPageStamp = IndexFloor & { undoRevision?: number };

/** Rows of the page have no entry in the rowid map yet, so they cannot be replaced. */
export class MessageIndexPageUnmapped extends Error {}

/** Another process changed index progress or recorded an undo since the host read. */
export class MessageIndexPageOutdated extends Error {}

/** The index has another message at a position of the page: the two histories differ there. */
export class MessageIndexDiverged extends Error {
    constructor(readonly ordinal: number) {
        super(`the index has another message at ordinal ${ordinal}`);
    }
}

/** The host's message at the position in front of a page. */
export interface PagePredecessor {
    ordinal: number;
    id: string;
}

export function indexBoundedMessagePage(
    db: Database,
    sessionId: string,
    sources: readonly MessageIndexSource[],
    watermark: number,
    fence: MessageIndexPageFence,
): void {
    indexItemsAfterOrdinal(
        db,
        sessionId,
        sources,
        watermark,
        (source) => source,
        fence,
        fence.floor,
        fence.predecessor,
    );
}

function indexItemsAfterOrdinal<T extends { ordinal: number }>(
    db: Database,
    sessionId: string,
    items: readonly T[],
    finalWatermark: number,
    toSource: (item: T) => MessageIndexSource,
    fence?: MessageIndexPageFence,
    floorBeforeRead?: MessageIndexPageStamp,
    predecessor?: PagePredecessor,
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
        if (getUndoneIndexBoundary(db, sessionId) !== null) {
            if (!fence && floorBeforeRead) throw new MessageIndexPageOutdated("undo pending");
            return 0;
        }
        fence?.onBegin?.();
        const currentWatermark = getLastIndexedOrdinal(db, sessionId);
        const currentFloor = readIndexFloor(db, sessionId);
        const dirtyFloor = currentFloor.floor;
        const effectiveWatermark =
            dirtyFloor === null
                ? currentWatermark
                : Math.min(currentWatermark, Math.max(0, dirtyFloor - 1));
        if (fence && effectiveWatermark !== fence.start) return 0;
        // Even a clean progress row can be newer than the page: an undo may have
        // already removed the rows and cleared its boundary.
        // Older writers lack the undo revision, so changes before this page's progress sample are not fenced.
        if (
            floorBeforeRead &&
            (!isSameFloor(currentFloor, floorBeforeRead) ||
                (floorBeforeRead.undoRevision !== undefined &&
                    floorBeforeRead.undoRevision !== readMessageIndexUndoRevision(db, sessionId)))
        ) {
            if (fence) return 0;
            throw new MessageIndexPageOutdated("index progress changed during the host read");
        }

        // A dirty rewind may delete only rowid-mapped documents. Deferring keeps the
        // existing prefix intact instead of duplicating legacy rows during startup.
        // The later pages of the rewind replace rows too, so all of them must be mapped.
        if (
            dirtyFloor !== null &&
            dirtyFloor <= Math.min(currentWatermark, finalWatermark) &&
            !messageFtsOrdinalRangeIsMapped(db, sessionId, dirtyFloor, currentWatermark)
        ) {
            if (fence) throw new MessageIndexPageUnmapped("legacy-unmapped");
            db.exec("COMMIT");
            committed = true;
            logSlowWriteTransaction("message_index_reconcile", transactionStartedAt);
            return 0;
        }

        // The page may only go on with the history that is indexed already. Messages that
        // another process indexed meanwhile are compared as well.
        for (const { ordinal, id } of predecessor
            ? [predecessor, ...sources.values()]
            : sources.values()) {
            const known = id === "" ? undefined : indexedIdAt(db, sessionId, ordinal);
            if (known !== undefined && known !== id) throw new MessageIndexDiverged(ordinal);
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
            if (indexMessageAtPosition(db, sessionId, message, now)) inserted += 1;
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
