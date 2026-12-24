/// <reference types="bun-types" />

import { afterEach, beforeEach, describe, expect, it } from "bun:test";
import { join } from "node:path";
import {
    type RawMessage,
    readRawSessionMessageByIdFromDb,
    readRawSessionMessagesFromDb,
} from "../../hooks/magic-context/read-session-raw";
import { setBootQuietPeriodForTests } from "../../plugin/boot-quiet";
import { type Database, indexCoordinationInput } from "../../shared/sqlite";
import { openTestDatabase, openTestDb } from "../../shared/test-db";
import { cleanupTestTempDir, createTestTempDir } from "../../shared/test-temp-dir";
import { renderSearchArchive } from "../../tools/ctx-expand/search-archive";
import { createV2RawMessageReader } from "../../v2/hooks/store";
import { V2StoreReader } from "../../v2/store-reader";
import { backfillMessageFtsRowidMapBatch } from "./message-fts-rowid-map";
import {
    getDirtyIndexFloor,
    getLastIndexedOrdinal,
    indexMessagesAfterOrdinal,
    indexSingleMessage,
    MESSAGE_INDEX_MAX_FTS_BYTES,
    MessageIndexDiverged,
    markMessageIndexDirty,
    messageIndexSkipKey,
} from "./message-index";
import {
    __resetMessageIndexAsyncForTests,
    clearSessionTracking,
    forgetDeletedSessionIndex,
    getMessageIndexQueueHeapStats,
    indexSingleMessageOffThread,
    type MessageReconciliationSource,
    scheduleClearAndReindex,
    scheduleIncrementalIndex,
    scheduleReconciliation,
} from "./message-index-async";
import { createMessageIndexReconciler } from "./message-index-reconcile-client";
import { reconcileFtsPage } from "./message-index-reconcile-worker";
import { deleteSessionScopedRows } from "./storage-session-tables";

const SESSION = "ses-edits";
const MESSAGES = 230;

let root: string;
let db: Database;

beforeEach(async () => {
    setBootQuietPeriodForTests(null);
    __resetMessageIndexAsyncForTests();
    root = createTestTempDir("edited-index-").dir;
    db = await openTestDatabase(join(root, "context.db"));
});

afterEach(() => {
    clearSessionTracking(SESSION);
    __resetMessageIndexAsyncForTests();
    db.close();
    cleanupTestTempDir(root);
});

const role = (ordinal: number) => (ordinal % 2 === 1 ? "user" : "assistant");
const originalText = (ordinal: number) => `secretword${ordinal} as first written`;

function message(ordinal: number, text = originalText(ordinal), version = 1): RawMessage {
    return {
        id: `m-${ordinal}`,
        ordinal,
        role: role(ordinal),
        parts: text ? [{ type: "text", text }] : [],
        version,
        createdAt: 1_000 + ordinal,
    };
}

const history = (count = MESSAGES) => Array.from({ length: count }, (_, i) => message(i + 1));

/** The stored text per message id, read from the search table itself. */
function indexedTexts(): Map<string, string> {
    const rows = db
        .prepare(
            "SELECT message_id AS id, content FROM message_history_fts WHERE session_id = ? ORDER BY rowid",
        )
        .all(SESSION) as Array<{ id: string; content: string }>;
    // A second row for one message would hide behind the map below.
    expect(new Set(rows.map((row) => row.id)).size).toBe(rows.length);
    return new Map(rows.map((row) => [row.id, row.content]));
}

/** Rowid map entries whose search row is gone. SQLite can reuse that rowid for another message. */
const danglingMapRows = () =>
    db
        .prepare(
            `SELECT message_ordinal AS ordinal FROM message_fts_rowid_map
             WHERE fts_rowid NOT IN (SELECT rowid FROM message_history_fts)`,
        )
        .all();

const searchHits = (word: string) =>
    db
        .prepare(
            "SELECT message_id AS id FROM message_history_fts WHERE session_id = ? AND message_history_fts MATCH ?",
        )
        .all(SESSION, word);

/** Counts row changes of the search table through its rowid map, which follows every one. */
function countIndexWrites(): () => number[] {
    db.exec(`CREATE TEMP TABLE index_writes (ordinal INTEGER);
        CREATE TEMP TRIGGER index_insert AFTER INSERT ON main.message_fts_rowid_map
            BEGIN INSERT INTO index_writes VALUES (NEW.message_ordinal); END;
        CREATE TEMP TRIGGER index_update AFTER UPDATE ON main.message_fts_rowid_map
            BEGIN INSERT INTO index_writes VALUES (NEW.message_ordinal); END;
        CREATE TEMP TRIGGER index_delete AFTER DELETE ON main.message_fts_rowid_map
            BEGIN INSERT INTO index_writes VALUES (OLD.message_ordinal); END;`);
    return () =>
        (
            db
                .prepare("SELECT DISTINCT ordinal FROM index_writes ORDER BY ordinal")
                .all() as Array<{ ordinal: number }>
        ).map((row) => row.ordinal);
}

async function settled(): Promise<void> {
    while (
        getMessageIndexQueueHeapStats().queueLength > 0 ||
        getMessageIndexQueueHeapStats().activeSessionLocks > 0
    )
        await new Promise<void>((resolve) => setTimeout(resolve, 1));
}

/**
 * Let every live index write fail as if another process held the writer. Only the
 * row writes fail: the repair position is stored in an earlier transaction, and a
 * trigger also reaches the connection that a worker thread opens for itself. With
 * `message_history_index` the repair position cannot be stored either.
 */
function failIndexWrites(table = "message_history_source"): () => void {
    for (const event of ["INSERT", "UPDATE"])
        db.exec(`CREATE TRIGGER busy_${event} BEFORE ${event} ON ${table}
            BEGIN SELECT RAISE(ABORT, 'database is locked'); END`);
    return () => db.exec("DROP TRIGGER busy_INSERT; DROP TRIGGER busy_UPDATE");
}

interface Host {
    source: MessageReconciliationSource;
    readOne: (sessionId: string, messageId: string) => RawMessage | null;
    edit(ordinal: number, text: string): void;
    stop(): Promise<void> | void;
}

/** OpenCode 1 hands in the whole session as one array, with the row's update time as version. */
function openCode1(): Host {
    const raw = openTestDb(join(root, "opencode.db"));
    raw.exec(`CREATE TABLE message (id TEXT PRIMARY KEY, session_id TEXT, time_created INTEGER, time_updated INTEGER, data TEXT);
        CREATE TABLE part (id TEXT PRIMARY KEY, message_id TEXT, session_id TEXT, time_created INTEGER, time_updated INTEGER, data TEXT);`);
    raw.transaction(() => {
        for (const { id, ordinal, role, parts } of history()) {
            raw.prepare("INSERT INTO message VALUES (?,?,?,?,?)").run(
                id,
                SESSION,
                ordinal,
                1,
                JSON.stringify({ role }),
            );
            raw.prepare("INSERT INTO part VALUES (?,?,?,?,?,?)").run(
                `p-${ordinal}`,
                id,
                SESSION,
                ordinal,
                1,
                JSON.stringify(parts[0]),
            );
        }
    })();
    return {
        source: (sessionId) => readRawSessionMessagesFromDb(raw, sessionId),
        readOne: (sessionId, id) => readRawSessionMessageByIdFromDb(raw, sessionId, id),
        edit(ordinal, text) {
            raw.prepare("UPDATE message SET time_updated = 2 WHERE id = ?").run(`m-${ordinal}`);
            raw.prepare("UPDATE part SET time_updated = 2, data = ? WHERE id = ?").run(
                JSON.stringify({ type: "text", text }),
                `p-${ordinal}`,
            );
        },
        stop: () => raw.close(),
    };
}

/** OpenCode 2 hands in pages without a version, read here or by the index worker. */
function openCode2(withWorker: boolean): Host {
    const path = join(root, "opencode2.db");
    const raw = openTestDb(path);
    raw.exec(`PRAGMA journal_mode=WAL;
        CREATE TABLE session_message (id TEXT PRIMARY KEY, session_id TEXT, type TEXT, seq INTEGER, time_created INTEGER, data TEXT);
        CREATE INDEX session_message_seq ON session_message(session_id,seq);`);
    const data = (ordinal: number, text: string) =>
        JSON.stringify(
            role(ordinal) === "user" ? { text } : { content: [{ type: "text", id: "t", text }] },
        );
    raw.transaction(() => {
        for (let i = 1; i <= MESSAGES; i++)
            raw.prepare("INSERT INTO session_message VALUES (?,?,?,?,?,?)").run(
                `m-${i}`,
                SESSION,
                role(i),
                i,
                i,
                data(i, originalText(i)),
            );
    })();
    const reader = createV2RawMessageReader(() => new V2StoreReader(path), path);
    const worker = withWorker ? createMessageIndexReconciler(db, () => false) : undefined;
    return {
        source: { ...reader, reconciliationWorker: worker },
        readOne: reader.findById,
        edit: (ordinal, text) =>
            raw
                .prepare("UPDATE session_message SET data = ? WHERE id = ?")
                .run(data(ordinal, text), `m-${ordinal}`),
        async stop() {
            if (worker) {
                // The pages must have come from the worker, or this host tests nothing new.
                expect(worker.stats().pages).toBeGreaterThan(0);
                expect(worker.stats().fallbacks).toBe(0);
            }
            await worker?.stop();
            raw.close();
        },
    };
}

describe.each([
    ["OpenCode 1", openCode1],
    ["OpenCode 2 without a worker", () => openCode2(false)],
    ["OpenCode 2 with the worker", () => openCode2(true)],
] as const)("edits whose live index write failed: %s", (_, start) => {
    it.each([
        ["another text", "replacement words that are longer than before", [5, 105, 205]],
        ["no text", "", [5, 105, 205]],
        ["a shorter text", "as", [5, 105, 205]],
        [
            "a text too large for the index",
            "large ".repeat(MESSAGE_INDEX_MAX_FTS_BYTES / 6 + 1),
            [5, 105, 205],
        ],
        ["another text in only one message", "replacement words", [105]],
    ])("leaves none of the old text after a reconciliation: %s", async (_kind, text, edited) => {
        const host = start();
        try {
            scheduleReconciliation(db, SESSION, host.source);
            await settled();
            expect(getLastIndexedOrdinal(db, SESSION)).toBe(MESSAGES);
            expect(searchHits("secretword205")).toHaveLength(1);

            const recover = failIndexWrites();
            for (const ordinal of edited) {
                host.edit(ordinal, text);
                scheduleIncrementalIndex(db, SESSION, `m-${ordinal}`, host.readOne);
            }
            await settled();
            expect(getDirtyIndexFloor(db, SESSION)).toBe(edited[0] as number);
            recover();
            // Drops the scheduled retries, like a host that stops here.
            clearSessionTracking(SESSION);

            scheduleReconciliation(db, SESSION, host.source);
            await settled();
            expect(getDirtyIndexFloor(db, SESSION)).toBeNull();
            expect(getLastIndexedOrdinal(db, SESSION)).toBe(MESSAGES);
            const tooLarge = text.length > MESSAGE_INDEX_MAX_FTS_BYTES;
            const texts = indexedTexts();
            const wrong = history().flatMap(({ id, ordinal }) => {
                const expected = edited.includes(ordinal)
                    ? tooLarge
                        ? ""
                        : text
                    : originalText(ordinal);
                return (texts.get(id) ?? "") === expected ? [] : [`${id}: ${texts.get(id)}`];
            });
            expect(wrong).toEqual([]);
            expect(danglingMapRows()).toEqual([]);
            for (const ordinal of edited) {
                expect(searchHits(`secretword${ordinal}`)).toEqual([]);
                expect(
                    renderSearchArchive(db, SESSION, ordinal, ordinal, 100_000, true) ?? "",
                ).not.toContain("secretword");
            }
        } finally {
            await host.stop();
        }
    });
});

describe("a reconciliation that passes messages it indexed before", () => {
    it("writes only the search rows whose text changed", () => {
        // Tool steps have no text and therefore no search row.
        const before = history().map((entry) =>
            entry.ordinal % 10 === 0 ? message(entry.ordinal, "") : entry,
        );
        indexMessagesAfterOrdinal(db, SESSION, before, 0);
        const after = [...before];
        after[4] = message(5, "edited near the start", 2);
        after[204] = message(205, "edited near the end", 2);
        markMessageIndexDirty(db, SESSION, 5);
        const page = (from: number, through: number) =>
            indexMessagesAfterOrdinal(
                db,
                SESSION,
                after.slice(from, through),
                from,
                Math.min(through, MESSAGES),
            );
        page(4, 104);
        const written = countIndexWrites();
        page(104, 204);
        expect(written()).toEqual([]);
        page(204, 304);
        expect(written()).toEqual([205]);
        expect(getLastIndexedOrdinal(db, SESSION)).toBe(MESSAGES);
        expect(searchHits("secretword205")).toEqual([]);
    });

    it.each([
        ["another text", "edited words"],
        ["no text", ""],
    ])("replaces the row when a live event reaches the message first: %s", (_, text) => {
        const before = history(110);
        indexMessagesAfterOrdinal(db, SESSION, before, 0);
        markMessageIndexDirty(db, SESSION, 5);
        indexMessagesAfterOrdinal(db, SESSION, before.slice(4, 104), 4, 104);
        expect(getLastIndexedOrdinal(db, SESSION)).toBe(104);
        // The next message is again the first one behind the watermark, but its old row exists.
        indexSingleMessage(db, SESSION, message(105, text, 2));
        expect(getLastIndexedOrdinal(db, SESSION)).toBe(105);
        expect(searchHits("secretword105")).toEqual([]);
        expect(indexedTexts().get("m-105")).toBe(text || undefined);
        expect(danglingMapRows()).toEqual([]);
    });

    it("replaces a row with the same text but another role", () => {
        const before = [message(1), message(2), message(3)];
        indexMessagesAfterOrdinal(db, SESSION, before, 0);
        db.prepare(
            "UPDATE message_history_index SET last_indexed_ordinal = 0 WHERE session_id = ?",
        ).run(SESSION);
        const changed = { ...message(3), role: "assistant" };
        indexMessagesAfterOrdinal(db, SESSION, [message(1), message(2), changed], 0);
        expect(
            db
                .prepare(
                    "SELECT message_id AS id, role, content FROM message_history_fts WHERE session_id = ? AND message_ordinal = 3",
                )
                .all(SESSION),
        ).toEqual([{ id: changed.id, role: changed.role, content: originalText(3) }]);
    });

    it("refuses a page with another message at an indexed position", () => {
        indexMessagesAfterOrdinal(db, SESSION, [message(1), message(2), message(3)], 0);
        db.prepare(
            "UPDATE message_history_index SET last_indexed_ordinal = 0 WHERE session_id = ?",
        ).run(SESSION);
        const page = [message(1), message(2), { ...message(3), id: "another" }];
        expect(() => indexMessagesAfterOrdinal(db, SESSION, page, 0)).toThrow(MessageIndexDiverged);
        expect(getLastIndexedOrdinal(db, SESSION)).toBe(0);
        expect([...indexedTexts().keys()]).toEqual(["m-1", "m-2", "m-3"]);
    });

    it("gives a message of another role no search row", () => {
        const system = { ...message(2), role: "system" };
        indexMessagesAfterOrdinal(db, SESSION, [message(1), system], 0);
        indexSingleMessage(
            db,
            SESSION,
            { ...message(3), role: "system" },
            undefined,
            undefined,
            undefined,
            system.id,
        );
        expect(getLastIndexedOrdinal(db, SESSION)).toBe(3);
        expect([...indexedTexts().keys()]).toEqual(["m-1"]);
    });

    it("waits when rows behind the first page cannot be replaced yet", () => {
        const before = history();
        indexMessagesAfterOrdinal(db, SESSION, before, 0);
        // The rows of a store from before the rowid map, half way through its backfill.
        db.prepare(
            "DELETE FROM message_fts_rowid_map WHERE session_id = ? AND message_ordinal > 150",
        ).run(SESSION);
        db.exec(`UPDATE message_fts_rowid_map_backfill_state
            SET completed = 0, watermark_rowid = (SELECT MAX(fts_rowid) FROM message_fts_rowid_map)`);
        const after = [...before];
        after[4] = message(5, "edited near the start", 2);
        after[204] = message(205, "edited near the end", 2);
        markMessageIndexDirty(db, SESSION, 5);
        const reconcile = () => {
            for (const from of [4, 104, 204])
                indexMessagesAfterOrdinal(
                    db,
                    SESSION,
                    after.slice(from, from + 100),
                    from,
                    Math.min(MESSAGES, from + 100),
                );
        };
        reconcile();
        expect(getDirtyIndexFloor(db, SESSION)).toBe(5);
        expect(indexedTexts().size).toBe(MESSAGES);

        db.exec(`INSERT INTO message_fts_rowid_map (session_id, message_ordinal, fts_rowid)
            SELECT session_id, message_ordinal, rowid FROM message_history_fts
            WHERE CAST(message_ordinal AS INTEGER) > 150;
            UPDATE message_fts_rowid_map_backfill_state SET completed = 1`);
        reconcile();
        expect(getDirtyIndexFloor(db, SESSION)).toBeNull();
        expect(indexedTexts().get("m-205")).toBe("edited near the end");
        expect(searchHits("secretword205")).toEqual([]);
    });

    it("counts the old text of replaced rows toward the limit of a worker page", async () => {
        const path = join(root, "opencode2.db");
        const raw = openTestDb(path);
        try {
            raw.exec(`PRAGMA journal_mode=WAL;
                CREATE TABLE session_message (id TEXT PRIMARY KEY, session_id TEXT, type TEXT, seq INTEGER, time_created INTEGER, data TEXT);
                CREATE INDEX session_message_seq ON session_message(session_id,seq);`);
            const large = "word ".repeat(12_000).trim();
            const before = Array.from({ length: 20 }, (_, i) => message(i + 1, `${large} ${i}`));
            // One row from before the size limit is larger than a whole page may be.
            const huge = db.prepare("UPDATE message_history_fts SET content = ? WHERE rowid = ?");
            indexMessagesAfterOrdinal(db, SESSION, before, 0);
            huge.run(
                "old ".repeat(100_000),
                (
                    db
                        .prepare(
                            "SELECT fts_rowid AS id FROM message_fts_rowid_map WHERE session_id = ? AND message_ordinal = 9",
                        )
                        .get(SESSION) as { id: number }
                ).id,
            );
            for (const { id, ordinal } of before)
                raw.prepare("INSERT INTO session_message VALUES (?,?,'user',?,?,?)").run(
                    id,
                    SESSION,
                    ordinal,
                    ordinal,
                    JSON.stringify({ text: `short ${ordinal}` }),
                );
            db.prepare(
                "UPDATE message_history_index SET last_indexed_ordinal = 0 WHERE session_id = ?",
            ).run(SESSION);
            const pages: number[] = [];
            for (let cursor = 0; cursor < 20; ) {
                const result = await reconcileFtsPage(db, {
                    hostPath: path,
                    sessionId: SESSION,
                    cursor,
                    watermark: 20,
                    cancelled: new SharedArrayBuffer(4),
                    ...indexCoordinationInput(),
                });
                if (result.kind !== "committed") throw new Error(`page ended as ${result.kind}`);
                pages.push(result.cursor);
                // Only the message that is too large by itself gets a page above the limit.
                if (result.cursor !== 9) expect(result.bytes).toBeLessThanOrEqual(256 * 1024);
                cursor = result.cursor;
            }
            expect(pages).toEqual([4, 8, 9, 13, 17, 20]);
            expect([...indexedTexts().values()].sort()).toEqual(
                before.map(({ ordinal }) => `short ${ordinal}`).sort(),
            );
        } finally {
            raw.close();
        }
    });
});

describe("the position a repair starts from", () => {
    const edited = (ordinal: number) => message(ordinal, `edited ${ordinal}`, 2);

    /** A host with the given edits, counting the pages a reconciliation reads. */
    function hostWith(edits: number[], count = MESSAGES) {
        const messages = history(count).map((entry) =>
            edits.includes(entry.ordinal) ? edited(entry.ordinal) : entry,
        );
        const host = {
            pagesRead: 0,
            getCount: () => messages.length,
            readPage: (_session: string, after: number, limit: number, through: number) => {
                // The check of the index end reads single messages.
                if (limit > 1) host.pagesRead++;
                return messages.slice(after, Math.min(after + limit, through));
            },
        };
        return host;
    }

    function failEdit(ordinal: number): void {
        const recover = failIndexWrites();
        expect(() => indexSingleMessage(db, SESSION, edited(ordinal))).toThrow("locked");
        recover();
    }

    /** Reconcile as a newly started process would, which knows only the store. */
    async function restartAndReconcile(host: ReturnType<typeof hostWith>): Promise<void> {
        __resetMessageIndexAsyncForTests();
        scheduleReconciliation(db, SESSION, host);
        await settled();
    }

    beforeEach(() => {
        indexMessagesAfterOrdinal(db, SESSION, history(), 0);
    });

    it("moves on when a retry succeeds, because a later edit may have failed too", async () => {
        failEdit(120);
        failEdit(5);
        expect(getDirtyIndexFloor(db, SESSION)).toBe(5);
        expect(indexSingleMessage(db, SESSION, edited(5))).toBe(true);
        expect(getDirtyIndexFloor(db, SESSION)).toBe(6);
        await restartAndReconcile(hostWith([5, 120]));
        expect(searchHits("secretword120")).toEqual([]);
        expect(indexedTexts().get("m-120")).toBe("edited 120");
        expect(getDirtyIndexFloor(db, SESSION)).toBeNull();
    });

    it("stays when a message above it succeeds", async () => {
        failEdit(5);
        failEdit(20);
        expect(indexSingleMessage(db, SESSION, edited(20))).toBe(true);
        expect(getDirtyIndexFloor(db, SESSION)).toBe(5);
        await restartAndReconcile(hostWith([5, 20]));
        expect(searchHits("secretword5")).toEqual([]);
        expect(getDirtyIndexFloor(db, SESSION)).toBeNull();
    });

    it("goes away when the retried message is the last one", async () => {
        failEdit(MESSAGES);
        expect(getDirtyIndexFloor(db, SESSION)).toBe(MESSAGES);
        expect(indexSingleMessage(db, SESSION, edited(MESSAGES))).toBe(true);
        expect(getDirtyIndexFloor(db, SESSION)).toBeNull();
        const host = hostWith([MESSAGES]);
        await restartAndReconcile(host);
        expect(host.pagesRead).toBe(0);
    });

    it("goes away with one reconciliation when nothing behind it differs", async () => {
        failEdit(5);
        indexSingleMessage(db, SESSION, edited(5));
        expect(getDirtyIndexFloor(db, SESSION)).toBe(6);
        const host = hostWith([5]);
        await restartAndReconcile(host);
        expect(getDirtyIndexFloor(db, SESSION)).toBeNull();
        expect(getLastIndexedOrdinal(db, SESSION)).toBe(MESSAGES);
        expect(host.pagesRead).toBe(3);
        // The next start has nothing left to read.
        await restartAndReconcile(host);
        expect(host.pagesRead).toBe(3);
    });

    describe("when the store refuses the position as well", () => {
        beforeEach(async () => {
            const recover = failIndexWrites("message_history_index");
            for (const ordinal of [120, 5])
                scheduleIncrementalIndex(db, SESSION, `m-${ordinal}`, edited(ordinal));
            await settled();
            expect(getDirtyIndexFloor(db, SESSION)).toBeNull();
            recover();
            // Drops the scheduled retries; errors other than a busy database have none.
            clearSessionTracking(SESSION);
        });

        it("is stored by the next live write of the session", async () => {
            scheduleIncrementalIndex(db, SESSION, "m-50", edited(50));
            await settled();
            expect(getDirtyIndexFloor(db, SESSION)).toBe(5);
            await restartAndReconcile(hostWith([5, 50, 120]));
            expect(searchHits("secretword5 OR secretword50 OR secretword120")).toEqual([]);
            expect(getDirtyIndexFloor(db, SESSION)).toBeNull();
        });

        it("is where the next reconciliation starts", async () => {
            const host = hostWith([5, 120]);
            scheduleReconciliation(db, SESSION, host);
            await settled();
            expect(searchHits("secretword5 OR secretword120")).toEqual([]);
            expect(getDirtyIndexFloor(db, SESSION)).toBeNull();
            // Once stored, the position is not applied a second time.
            const read = host.pagesRead;
            clearSessionTracking(SESSION);
            scheduleReconciliation(db, SESSION, host);
            await settled();
            expect(host.pagesRead).toBe(read);
        });
    });

    describe("for a message indexed before its source was recorded", () => {
        beforeEach(() => {
            db.prepare("DELETE FROM message_history_source WHERE session_id = ?").run(SESSION);
        });

        it.each([
            ["another text", "edited 205"],
            ["no text", ""],
        ])("a live edit leaves only the new text: %s", async (_, text) => {
            while (!backfillMessageFtsRowidMapBatch(db).completed);
            await indexSingleMessageOffThread(db, SESSION, message(205, text, 2));
            expect(searchHits("secretword205")).toEqual([]);
            expect(indexedTexts().get("m-205")).toBe(text || undefined);
            expect(indexedTexts().size).toBe(text ? MESSAGES : MESSAGES - 1);
            expect(danglingMapRows()).toEqual([]);
            expect(getDirtyIndexFloor(db, SESSION)).toBeNull();
        });

        it("a live edit waits for the rowid map instead of adding a second row", async () => {
            // The one-time backfill of the map has reached message 150.
            db.prepare(
                "DELETE FROM message_fts_rowid_map WHERE session_id = ? AND message_ordinal > 150",
            ).run(SESSION);
            db.exec(`UPDATE message_fts_rowid_map_backfill_state
                SET completed = 0, watermark_rowid = (SELECT MAX(fts_rowid) FROM message_fts_rowid_map)`);
            expect(await indexSingleMessageOffThread(db, SESSION, edited(205))).toBe(false);
            const host = hostWith([205]);
            await restartAndReconcile(host);
            expect(indexedTexts().size).toBe(MESSAGES);
            expect(getDirtyIndexFloor(db, SESSION)).toBe(205);

            while (!backfillMessageFtsRowidMapBatch(db).completed);
            await restartAndReconcile(host);
            expect(indexedTexts().get("m-205")).toBe("edited 205");
            expect(indexedTexts().size).toBe(MESSAGES);
            expect(searchHits("secretword205")).toEqual([]);
            expect(getDirtyIndexFloor(db, SESSION)).toBeNull();
        });
    });

    it("is remembered for the last indexed message as well", async () => {
        const recover = failIndexWrites("message_history_index");
        scheduleIncrementalIndex(db, SESSION, `m-${MESSAGES}`, edited(MESSAGES));
        await settled();
        recover();
        clearSessionTracking(SESSION);
        scheduleReconciliation(db, SESSION, hostWith([MESSAGES]));
        await settled();
        expect(indexedTexts().get(`m-${MESSAGES}`)).toBe(`edited ${MESSAGES}`);
        expect(getDirtyIndexFloor(db, SESSION)).toBeNull();
    });

    it("stays remembered while the store refuses it again", async () => {
        const recover = failIndexWrites("message_history_index");
        scheduleIncrementalIndex(db, SESSION, "m-5", edited(5));
        await settled();
        const host = hostWith([5]);
        scheduleReconciliation(db, SESSION, host);
        await settled();
        expect(indexedTexts().get("m-5")).toBe(originalText(5));
        recover();
        clearSessionTracking(SESSION);
        scheduleReconciliation(db, SESSION, host);
        await settled();
        expect(indexedTexts().get("m-5")).toBe("edited 5");
        expect(getDirtyIndexFloor(db, SESSION)).toBeNull();
    });

    describe("when live writes are dropped before they ran", () => {
        // A fixed message object can be older than the host's text by now.
        const outdated = (ordinal: number) => message(ordinal, `outdated ${ordinal}`, 2);
        type Source = Parameters<typeof scheduleIncrementalIndex>[3];
        const waiting: Array<[string, (ordinal: number) => Source]> = [
            ["a reader in the settle window", (ordinal) => () => edited(ordinal)],
            ["a message object in the settle window", outdated],
            [
                "a reader still being prepared",
                (ordinal) =>
                    Object.assign(() => edited(ordinal), {
                        prepare: () => new Promise<boolean>(() => {}),
                    }),
            ],
            [
                "a reader waiting for a retry",
                () => () => {
                    throw new Error("database is locked");
                },
            ],
            [
                "a reader that was not ready",
                () => Object.assign(() => null, { prepare: async () => false }),
            ],
        ];

        async function startWrites(
            kind: string,
            source: (ordinal: number) => Source,
            ordinals: number[],
        ): Promise<void> {
            for (const ordinal of ordinals)
                scheduleIncrementalIndex(db, SESSION, `m-${ordinal}`, source(ordinal));
            if (kind.endsWith("settle window")) return;
            while (getMessageIndexQueueHeapStats().incrementalTimers > 0)
                await new Promise<void>((resolve) => setTimeout(resolve, 1));
            for (let turn = 0; turn < 3; turn++)
                await new Promise<void>((resolve) => setImmediate(resolve));
        }

        it.each(waiting)("an undo repairs the kept message only: %s", async (kind, source) => {
            const host = hostWith([5], 150);
            await startWrites(kind, source, [5, 200]);
            scheduleClearAndReindex(db, SESSION, host, "m-151");
            await settled();
            expect(indexedTexts().get("m-5")).toBe("edited 5");
            expect(searchHits("secretword5 OR outdated OR secretword200")).toEqual([]);
            expect(indexedTexts().size).toBe(150);
            expect(getLastIndexedOrdinal(db, SESSION)).toBe(150);
            expect(getDirtyIndexFloor(db, SESSION)).toBeNull();
        });

        it.each(waiting)("leaving the session repairs it on return: %s", async (kind, source) => {
            const host = hostWith([5]);
            await startWrites(kind, source, [5]);
            clearSessionTracking(SESSION);
            scheduleReconciliation(db, SESSION, host);
            await settled();
            expect(indexedTexts().get("m-5")).toBe("edited 5");
            expect(searchHits("secretword5 OR outdated")).toEqual([]);
            expect(getDirtyIndexFloor(db, SESSION)).toBeNull();
        });

        it("an undo reads nothing again when only undone or new messages waited", async () => {
            const host = hostWith([], 150);
            for (const ordinal of [200, 231])
                scheduleIncrementalIndex(db, SESSION, `m-${ordinal}`, edited(ordinal));
            scheduleClearAndReindex(db, SESSION, host, "m-151");
            await settled();
            expect(host.pagesRead).toBe(0);
            expect(indexedTexts().size).toBe(150);
        });

        it("an undo of the whole session leaves nothing to repair", async () => {
            scheduleIncrementalIndex(db, SESSION, "m-5", outdated(5));
            scheduleClearAndReindex(db, SESSION, hostWith([], 0), "m-1");
            await settled();
            expect(indexedTexts().size).toBe(0);
            expect(getDirtyIndexFloor(db, SESSION)).toBeNull();
        });

        it("a deleted session keeps no trace of them", async () => {
            scheduleIncrementalIndex(db, SESSION, "m-5", outdated(5));
            forgetDeletedSessionIndex(SESSION);
            db.transaction(() => deleteSessionScopedRows(db, [SESSION])).immediate();
            await settled();
            expect(indexedTexts().size).toBe(0);
            // The same id can come back by an import, and then has nothing to repair.
            indexMessagesAfterOrdinal(db, SESSION, history(), 0);
            const host = hostWith([]);
            scheduleReconciliation(db, SESSION, host);
            await settled();
            expect(host.pagesRead).toBe(0);
        });

        it("a later write that succeeds leaves nothing to repair", async () => {
            scheduleIncrementalIndex(db, SESSION, "m-5", () => {
                throw new Error("the host store cannot be read");
            });
            await settled();
            scheduleIncrementalIndex(db, SESSION, "m-5", () => edited(5));
            await settled();
            expect(indexedTexts().get("m-5")).toBe("edited 5");
            const host = hostWith([5]);
            scheduleReconciliation(db, SESSION, host);
            await settled();
            expect(host.pagesRead).toBe(0);
        });
    });
});

describe("the stored version of a source", () => {
    const versions = [
        ["a number, as OpenCode 1 has", 1234, "1234"],
        ["a string, as Pi has", "2026-01-02T03:04:05.000Z", "2026-01-02T03:04:05.000Z"],
        ["none, as OpenCode 2 has", undefined, ""],
    ] as const;
    const storedVersions = () =>
        db
            .prepare(
                "SELECT source_version AS version FROM message_history_source WHERE session_id = ? ORDER BY message_ordinal",
            )
            .all(SESSION)
            .map((row) => (row as { version: string }).version);

    it.each(
        versions,
    )("is the same from the live path and from a reconciliation: %s", async (_, version) => {
        const [first, second] = [1, 2].map((ordinal) => ({ ...message(ordinal), version }));
        if (!first || !second) throw new Error("missing fixture");
        indexMessagesAfterOrdinal(db, SESSION, [first], 0, 1);
        await indexSingleMessageOffThread(db, SESSION, second, {
            previousId: first.id,
            between: [],
        });
        const [reconciled, live] = storedVersions();
        expect(live).toBe(reconciled as string);

        const written = countIndexWrites();
        // An unchanged message that the other path indexed is not written again.
        expect(await indexSingleMessageOffThread(db, SESSION, first)).toBe(false);
        expect(indexSingleMessage(db, SESSION, second)).toBe(false);
        expect(written()).toEqual([]);
    });

    it.each(versions)("needs no rewrite of rows in the older form: %s", (_, version, older) => {
        const entry = { ...message(1), version };
        indexMessagesAfterOrdinal(db, SESSION, [entry], 0, 1);
        db.prepare("UPDATE message_history_source SET source_version = ?, updated_at = 7").run(
            older,
        );
        const written = countIndexWrites();
        expect(indexSingleMessage(db, SESSION, entry)).toBe(false);
        expect(written()).toEqual([]);
        expect(db.prepare("SELECT updated_at AS at FROM message_history_source").get()).toEqual({
            at: 7,
        });
        // The older form still shows a changed version.
        expect(indexSingleMessage(db, SESSION, { ...entry, version: 5678 })).toBe(true);
    });
});

it("deletes a session's records of messages too large for the index", () => {
    const large = "large ".repeat(MESSAGE_INDEX_MAX_FTS_BYTES / 6 + 1);
    // Ids that a pattern or a plain prefix would confuse with the deleted one.
    const others = [`${SESSION}-2`, `${SESSION}"`, "ses", "ses_edits"];
    const all = [SESSION, ...others].map((session) => [
        session,
        messageIndexSkipKey(session, "m-2"),
    ]);
    for (const [session] of all)
        indexMessagesAfterOrdinal(db, session as string, [message(1), message(2, large)], 0, 2);
    const keys = () =>
        db
            .prepare(
                "SELECT key FROM schema_migrations_meta WHERE key LIKE 'message_index_skip:%' ORDER BY key",
            )
            .all()
            .map((row) => (row as { key: string }).key);
    expect(keys()).toEqual(all.map(([, key]) => key as string).sort());
    db.transaction(() => deleteSessionScopedRows(db, [SESSION])).immediate();
    expect(keys()).toEqual(
        all
            .slice(1)
            .map(([, key]) => key as string)
            .sort(),
    );
});
