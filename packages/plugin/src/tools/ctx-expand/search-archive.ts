import { withMessageFtsSessionFilter } from "../../features/magic-context/message-fts-session-filter";
import { getUndoneIndexBoundary } from "../../features/magic-context/message-index";
import {
    getMessageIndexEpoch,
    isMessageIndexSearchable,
} from "../../features/magic-context/message-index-async";
import {
    liveTailRangeTouchesUnresolvedCoverage,
    rangeHasHiddenMessages,
} from "../../features/magic-context/message-visibility";
import type { ContextDatabase } from "../../features/magic-context/storage";
import { runSessionWarmupWorker } from "../../hooks/magic-context/raw-ordinal-warmup";
import {
    hasRawMessageProvider,
    rawMessageOffThreadRangeReader,
    rawMessageWorkerSource,
    readRawSessionMessageIdOrdinalsForRange,
} from "../../hooks/magic-context/read-session-chunk";
import { openCodeDbExists, withReadOnlySessionDb } from "../../hooks/magic-context/read-session-db";
import { estimateTokens } from "../../hooks/magic-context/read-session-formatting";
import { getSqliteDatabasePath } from "../../shared/sqlite";
import { readV2ArchiveOffThread } from "./v2-archive-reader";

interface ArchiveRow {
    ordinal: number;
    id: string;
    role: string;
    content: string;
}

let archiveReadsOnThisThread = 0;

/** @internal Counts every archive render so tests can detect accidental serving-thread reads. */
export function getArchiveReadsOnThisThreadForTest(): number {
    return archiveReadsOnThisThread;
}

function liveTailRefusal(start: number, end: number, lastCompartmentEnd: number): string {
    return `Range ${start}-${end} is entirely within the live tail (after the last compacted message ${lastCompartmentEnd}); those messages are already visible in context.`;
}

export function unresolvedLiveTailRefusal(
    db: ContextDatabase,
    sessionId: string,
    start: number,
    end: number,
    lastCompartmentEnd: number,
): string | null {
    return liveTailRangeTouchesUnresolvedCoverage(db, sessionId, start, end, lastCompartmentEnd)
        ? liveTailRefusal(start, end, lastCompartmentEnd)
        : null;
}

/**
 * Read with the archive closed while an undo waits to be recorded, like search: until
 * then nothing in the store tells undone messages from kept ones. Only this process
 * knows about the undo, so a worker has to be told. An undo that arrives during the
 * read makes its result unusable, so it is read again.
 */
export async function readWithArchiveState<T>(
    sessionId: string,
    read: (closed: boolean) => Promise<T>,
): Promise<T> {
    const epoch = getMessageIndexEpoch(sessionId);
    const result = await read(!isMessageIndexSearchable(sessionId));
    return getMessageIndexEpoch(sessionId) === epoch
        ? result
        : read(!isMessageIndexSearchable(sessionId));
}

/** Recover indexed text when the host no longer holds the cited messages. */
export function renderSearchArchive(
    db: ContextDatabase,
    sessionId: string,
    start: number,
    end: number,
    tokenBudget: number,
    archiveOnly = false,
    readRawIds = () => readRawSessionMessageIdOrdinalsForRange(sessionId, start, end),
    liveTailAfter?: number,
    closed = !isMessageIndexSearchable(sessionId),
): string | null {
    archiveReadsOnThisThread += 1;
    let rawIds: Map<string, number> | undefined;
    if (liveTailAfter !== undefined) {
        rawIds = readRawIds();
        if (!rangeHasHiddenMessages(db, sessionId, rawIds, liveTailAfter, start, end)) {
            return liveTailRefusal(start, end, liveTailAfter);
        }
    }
    if (closed) return null;
    return withMessageFtsSessionFilter(db, sessionId, (sessionFirst) => {
        // Rows above this ordinal were undone and wait for their deletion.
        const through = Math.min(end, getUndoneIndexBoundary(db, sessionId) ?? end);
        // The sidecar bounds modern stores to this session and ordinal range. A
        // legacy store can still have unmapped FTS rows, so retain a direct read.
        const rows = db.prepare(
            sessionFirst
                ? `SELECT f.message_ordinal AS ordinal, f.message_id AS id, f.role, f.content
                   FROM message_fts_rowid_map AS m
                   JOIN message_history_fts AS f ON f.rowid = m.fts_rowid
                   WHERE m.session_id = ? AND m.message_ordinal BETWEEN ? AND ?
                     AND f.session_id = ? AND f.message_ordinal BETWEEN ? AND ?
                   ORDER BY m.message_ordinal`
                : `SELECT message_ordinal AS ordinal, message_id AS id, role, content
                   FROM message_history_fts
                   WHERE session_id = ? AND message_ordinal BETWEEN ? AND ?
                   ORDER BY CAST(message_ordinal AS INTEGER)`,
        );
        const blocks: string[] = [];
        let tokens = 0;
        let lastOrdinal = start - 1;
        let truncated = false;
        const bindings = sessionFirst
            ? [sessionId, start, through, sessionId, start, through]
            : [sessionId, start, through];
        for (const row of rows.iterate(...bindings) as Iterable<ArchiveRow>) {
            if (!row.content) continue;
            if (!archiveOnly) {
                rawIds ??= readRawIds();
                if (rawIds.get(row.id) === row.ordinal) continue;
            }
            const block = `[${row.ordinal}] ${row.role === "user" ? "U" : "A"}: ${row.content}`;
            const cost = estimateTokens(block);
            if (blocks.length > 0 && tokens + cost > tokenBudget) {
                truncated = true;
                break;
            }
            blocks.push(block);
            tokens += cost;
            lastOrdinal = row.ordinal;
        }
        if (blocks.length === 0) return null;
        const text = [
            "From the search archive: indexed text only; no surrounding messages or tool output.",
            "",
            ...blocks,
        ];
        if (truncated) {
            text.push(
                "",
                `Truncated at message ${lastOrdinal} (budget: ~${tokenBudget} tokens). Call ctx_expand(start=${lastOrdinal + 1}, end=${end}) for more archived text.`,
            );
        }
        return text.join("\n");
    });
}

/** File-backed archive and exact raw-ordinal scans must not run on the serving thread. */
export async function renderSearchArchiveOffThread(
    db: ContextDatabase,
    sessionId: string,
    start: number,
    end: number,
    tokenBudget: number,
    archiveOnly = false,
    liveTailAfter?: number,
): Promise<string | null> {
    const path = getSqliteDatabasePath(db);
    const provider = hasRawMessageProvider(sessionId);
    const source = rawMessageWorkerSource(sessionId);
    const offThreadReader = rawMessageOffThreadRangeReader(sessionId);
    let rawIds: Map<string, number> | undefined;
    if (!archiveOnly && !source && offThreadReader) {
        try {
            rawIds = await offThreadReader(start, end);
        } catch (error) {
            throw new Error(`Search archive worker unavailable: ${String(error)}`);
        }
    }
    // Private in-memory archives cannot be reopened. Their archive rows are cheap
    // to read here, but a provider's raw store must still never be scanned here.
    if (!path) {
        return renderSearchArchive(
            db,
            sessionId,
            start,
            end,
            tokenBudget,
            archiveOnly,
            rawIds
                ? () => rawIds
                : provider
                  ? () => {
                        throw new Error(
                            "Search archive worker unavailable: private archive has no off-thread source",
                        );
                    }
                  : undefined,
            liveTailAfter,
        );
    }
    if (!archiveOnly && source) {
        return readWithArchiveState(sessionId, (closed) =>
            readV2ArchiveOffThread(path, source.path, sessionId, {
                kind: "archive",
                start,
                end,
                tokenBudget,
                archiveOnly,
                liveTailAfter,
                closed,
            }),
        );
    }
    if (!archiveOnly && provider && !rawIds) {
        throw new Error(
            "Search archive worker unavailable: raw-message provider has no off-thread source",
        );
    }
    const rawPath =
        !archiveOnly && !provider && openCodeDbExists()
            ? withReadOnlySessionDb(getSqliteDatabasePath)
            : null;
    const result = await readWithArchiveState(sessionId, (closed) =>
        runSessionWarmupWorker(
            {
                path,
                sessionId,
                searchArchive: {
                    start,
                    end,
                    tokenBudget,
                    archiveOnly,
                    rawPath,
                    rawIds: rawIds ? [...rawIds] : undefined,
                    liveTailAfter,
                    closed,
                },
            },
            {},
        ),
    );
    if ("searchArchive" in result) return result.searchArchive;
    // Falling back to a synchronous scan on worker failure recreates the stall.
    throw new Error(
        `Search archive worker unavailable: ${"failure" in result ? `${result.failure}: ${result.detail}` : "unexpected reply"}`,
    );
}
