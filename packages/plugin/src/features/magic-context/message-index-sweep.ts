import { createHash } from "node:crypto";
import type { RawMessageParts } from "../../hooks/magic-context/read-session-raw";
import type { Database } from "../../shared/sqlite";
import { logSlowWriteTransaction } from "../../shared/write-transaction-timing";
import { getMessageFtsRowidMapBackfillProgress } from "./message-fts-rowid-map";
import {
    deleteSearchRow,
    indexMessageAtPosition,
    messageIndexSkipKey,
    messageIndexSweptKey,
    toMessageIndexSource,
} from "./message-index";
import { markMessagesUndone } from "./message-index-undo";

/**
 * Versions up to 0.49.162 could record a message's new source while its search row
 * kept the old text. Nothing else notices this, because the source looks current.
 * They could also put a message at a position of another history. So each chat is
 * compared once: every stored text against the hash in its source row, and every id
 * against the host's. Only a message whose text differs is read from the host again.
 *
 * A key in the store holds the last compared ordinal, or "done".
 */

/** One step ends at the first of these limits, so other work can go on in between. */
const MAX_STEP_HOST_READS = 100;
const MAX_STEP_BYTES = 256 * 1024;
const MAX_STEP_MS = 25;
/** Chats from before sources were recorded have gaps. A step does not reach across a long one. */
const MAX_STEP_SPAN = 1000;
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
    /**
     * "waiting" when the index is not settled enough to be compared now. "diverged" when
     * the host has another message at a position; the undo is recorded from there on.
     */
    state: "more" | "done" | "waiting" | "diverged";
    repaired: number;
}

export interface SweepHost {
    /**
     * One message, or null when the host no longer has it. `through` is the last
     * position this step can ask for, for a host that reads several in one pass.
     */
    readMessage(
        messageId: string,
        ordinal: number,
        through: number,
    ): RawMessageParts | null | undefined;
    /** The ids behind a position, in order; empty for a message the host cannot reach. */
    readIds?(afterOrdinal: number, limit: number): string[];
}

interface SweepPlan {
    /** The last compared ordinal. */
    last: number;
    done: boolean;
    divergedAt?: number;
    different: Array<{ stored: StoredMessage; current: RawMessageParts | null | undefined }>;
}

/**
 * Compare one step without writing. A message the host no longer has loses its old
 * text without a replacement: the hash proves that it is not the last known text.
 */
export function compareStoredTexts(
    db: Database,
    sessionId: string,
    host: SweepHost,
): SweepPlan | Pick<SweepStep, "state"> {
    const progress = storedProgress(db, sessionId);
    if (progress === DONE) return { state: "done" };
    if (!getMessageFtsRowidMapBackfillProgress(db).completed) return { state: "waiting" };

    const startedAt = performance.now();
    const start = Number(progress ?? 0);
    const rows = db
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
        .iterate(sessionId, start, MAX_STEP_HOST_READS - 1) as Iterable<StoredMessage>;
    const page: Array<{ stored: StoredMessage; differs: boolean }> = [];
    let bytes = 0;
    let done = true;
    for (const stored of rows) {
        const first = page[0]?.stored.ordinal ?? stored.ordinal;
        if (stored.ordinal - first >= MAX_STEP_SPAN) {
            done = false;
            break;
        }
        page.push({ stored, differs: !hasExpectedText(db, sessionId, stored) });
        bytes += Buffer.byteLength(stored.content ?? "");
        done = false;
        if (bytes >= MAX_STEP_BYTES || performance.now() - startedAt >= MAX_STEP_MS) break;
        done = page.length < MAX_STEP_HOST_READS - 1;
    }
    const first = page[0]?.stored.ordinal ?? 0;
    const end = page.at(-1)?.stored.ordinal ?? 0;
    const ids = page.length > 0 ? (host.readIds?.(first - 1, end - first + 1) ?? []) : [];
    const lastDifferent = page.filter((entry) => entry.differs).at(-1)?.stored.ordinal ?? 0;

    const plan: SweepPlan = { last: start, done, different: [] };
    for (const { stored, differs } of page) {
        // Positions a Pi branch could not reach share one source row without an id.
        const known = stored.id || stored.rowId;
        const isOther = (id: string | undefined) => Boolean(id && known && id !== known);
        const diverged = { last: stored.ordinal - 1, done: false, divergedAt: stored.ordinal };
        if (isOther(ids[stored.ordinal - first])) return { ...plan, ...diverged };
        if (differs) {
            // At least one message is read in each step, however long that takes.
            if (plan.different.length > 0 && performance.now() - startedAt >= MAX_STEP_MS)
                return { ...plan, done: false };
            const current = host.readMessage(stored.id, stored.ordinal, lastDifferent);
            if (isOther(current?.id)) return { ...plan, ...diverged };
            plan.different.push({ stored, current });
        }
        plan.last = stored.ordinal;
    }
    return plan;
}

/** Repair what one step found, and store how far the comparison got. */
export function applyComparison(
    db: Database,
    sessionId: string,
    plan: ReturnType<typeof compareStoredTexts>,
): SweepStep {
    if ("state" in plan) return { state: plan.state, repaired: 0 };
    const { last, divergedAt } = plan;
    const different = plan.different.map(({ stored, current }) => ({
        stored,
        source: current?.id
            ? toMessageIndexSource({ ...current, ordinal: stored.ordinal })
            : undefined,
    }));
    let repaired = 0;
    let transactionStartedAt = 0;
    db.transaction(() => {
        transactionStartedAt = performance.now();
        const unchanged = db.prepare(
            `SELECT 1 FROM message_history_source
             WHERE session_id = ? AND message_id = ? AND message_ordinal = ?
               AND normalized_content_hash = ?`,
        );
        for (const { stored, source } of different) {
            // Another process wrote this message after it was read here.
            if (!unchanged.get(sessionId, stored.id, stored.ordinal, stored.hash)) continue;
            if (source) indexMessageAtPosition(db, sessionId, source, Date.now());
            else if (stored.rowId === stored.id) deleteSearchRow(db, sessionId, stored.ordinal);
            else continue;
            repaired++;
        }
        db.prepare(
            "INSERT INTO schema_migrations_meta(key,value) VALUES (?,?) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        ).run(messageIndexSweptKey(sessionId), plan.done ? DONE : String(last));
    }).immediate();
    logSlowWriteTransaction("message_index_sweep", transactionStartedAt);
    if (divergedAt !== undefined) {
        markMessagesUndone(db, sessionId, divergedAt - 1);
        return { state: "diverged", repaired };
    }
    return { state: plan.done ? "done" : "more", repaired };
}

export function sweepSearchTexts(db: Database, sessionId: string, host: SweepHost): SweepStep {
    return applyComparison(db, sessionId, compareStoredTexts(db, sessionId, host));
}
