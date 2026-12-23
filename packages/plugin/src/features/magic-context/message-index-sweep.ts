import { createHash } from "node:crypto";
import type { RawMessageParts } from "../../hooks/magic-context/read-session-raw";
import type { Database } from "../../shared/sqlite";
import { logSlowWriteTransaction } from "../../shared/write-transaction-timing";
import { getMessageFtsRowidMapBackfillProgress } from "./message-fts-rowid-map";
import {
    deleteSearchRow,
    getUndoneIndexBoundary,
    indexMessageAtPosition,
    MESSAGE_INDEX_MAX_FTS_BYTES,
    type MessageIndexSource,
    messageIndexSkipKey,
    messageIndexSweptKey,
    toMessageIndexSource,
} from "./message-index";

/**
 * Versions up to 0.49.160 could record a message's new source while its search row
 * kept the old text. Nothing else notices this, because the source looks current.
 * So each chat is compared once: every stored text against the hash in its source
 * row. That needs no host. Only a message that differs is read from the host again.
 *
 * A key in the store holds the last compared ordinal, or "done".
 */

const MAX_PAGE_ROWS = 500;
const MAX_PAGE_BYTES = 256 * 1024;
const DONE = "done";
const NO_TEXT = createHash("sha256").update("").digest("hex");

interface StoredMessage {
    ordinal: number;
    id: string;
    role: string;
    hash: string;
    rowId: string | null;
    rowRole: string | null;
    content: string | null;
}

function storedProgress(db: Database, sessionId: string): string | undefined {
    const row = db
        .prepare("SELECT value FROM schema_migrations_meta WHERE key = ?")
        .get(messageIndexSweptKey(sessionId)) as { value: string } | null | undefined;
    return row?.value;
}

export function isSearchTextSwept(db: Database, sessionId: string): boolean {
    return storedProgress(db, sessionId) === DONE;
}

function hasExpectedText(db: Database, sessionId: string, message: StoredMessage): boolean {
    // Positions that a Pi branch no longer reaches share one source row without an id.
    if (message.id === "") return true;
    if (message.content === null)
        // Messages too large for the index have a record instead of a search row.
        return (
            message.hash === NO_TEXT ||
            Boolean(
                db
                    .prepare("SELECT 1 FROM schema_migrations_meta WHERE key = ?")
                    .get(messageIndexSkipKey(sessionId, message.id)),
            )
        );
    return (
        message.rowId === message.id &&
        message.rowRole === message.role &&
        createHash("sha256").update(message.content).digest("hex") === message.hash
    );
}

export interface SweepStep {
    /** "waiting" when the index is not settled enough to be compared now. */
    state: "more" | "done" | "waiting";
    repaired: number;
}

/**
 * Compare one page and repair what differs. `readMessage` reads one message from the
 * host; null means that the host no longer has it. The old text then goes without a
 * replacement: the hash proves that it is not the message's last known text.
 */
export function sweepSearchTexts(
    db: Database,
    sessionId: string,
    readMessage: (messageId: string, ordinal: number) => RawMessageParts | null | undefined,
): SweepStep {
    const stored = storedProgress(db, sessionId);
    if (stored === DONE) return { state: "done", repaired: 0 };
    if (
        getUndoneIndexBoundary(db, sessionId) !== null ||
        !getMessageFtsRowidMapBackfillProgress(db).completed
    )
        return { state: "waiting", repaired: 0 };

    let last = Number(stored ?? 0);
    let bytes = 0;
    let rows = 0;
    const different: Array<{ stored: StoredMessage; source?: MessageIndexSource }> = [];
    const page = db
        .prepare(
            `SELECT source.message_ordinal AS ordinal, source.message_id AS id, source.role,
                    source.normalized_content_hash AS hash, fts.message_id AS rowId,
                    fts.role AS rowRole, fts.content
             FROM message_history_source AS source
             LEFT JOIN message_fts_rowid_map AS map ON map.session_id = source.session_id
                 AND map.message_ordinal = source.message_ordinal
             LEFT JOIN message_history_fts AS fts ON fts.rowid = map.fts_rowid
             WHERE source.session_id = ? AND source.message_ordinal > ?
             ORDER BY source.message_ordinal LIMIT ?`,
        )
        .iterate(sessionId, last, MAX_PAGE_ROWS) as Iterable<StoredMessage>;
    for (const message of page) {
        rows++;
        last = message.ordinal;
        bytes += Buffer.byteLength(message.content ?? "");
        if (!hasExpectedText(db, sessionId, message)) {
            const current = readMessage(message.id, message.ordinal);
            const source = current?.id
                ? toMessageIndexSource({ ...current, ordinal: message.ordinal })
                : undefined;
            different.push({ stored: message, source });
            bytes += Math.min(
                Buffer.byteLength(source?.content ?? ""),
                MESSAGE_INDEX_MAX_FTS_BYTES,
            );
        }
        if (bytes >= MAX_PAGE_BYTES) break;
    }
    const done = rows < MAX_PAGE_ROWS && bytes < MAX_PAGE_BYTES;

    let repaired = 0;
    let transactionStartedAt = 0;
    db.transaction(() => {
        transactionStartedAt = performance.now();
        const unchanged = db.prepare(
            `SELECT 1 FROM message_history_source
             WHERE session_id = ? AND message_id = ? AND message_ordinal = ?
               AND normalized_content_hash = ?`,
        );
        for (const { stored: message, source } of different) {
            // Another process wrote this message after it was read here.
            if (!unchanged.get(sessionId, message.id, message.ordinal, message.hash)) continue;
            if (source) indexMessageAtPosition(db, sessionId, source, Date.now());
            else if (message.rowId === message.id) deleteSearchRow(db, sessionId, message.ordinal);
            else continue;
            repaired++;
        }
        db.prepare(
            "INSERT INTO schema_migrations_meta(key,value) VALUES (?,?) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        ).run(messageIndexSweptKey(sessionId), done ? DONE : String(last));
    }).immediate();
    logSlowWriteTransaction("message_index_sweep", transactionStartedAt);
    return { state: done ? "done" : "more", repaired };
}
