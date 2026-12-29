/// <reference types="bun-types" />

import { afterEach, beforeEach, describe, expect, it, spyOn } from "bun:test";
import { join } from "node:path";
import type { RawMessage } from "../../hooks/magic-context/read-session-raw";
import * as bootQuiet from "../../plugin/boot-quiet";
import type { Database } from "../../shared/sqlite";
import { closeQuietly } from "../../shared/sqlite-helpers";
import { openTestDb } from "../../shared/test-db";
import { cleanupTestTempDir, createTestTempDir } from "../../shared/test-temp-dir";
import { renderSearchArchive } from "../../tools/ctx-expand/search-archive";
import { buildCanonicalChunkTextFromFts } from "./compartment-chunk-embedding";
import { incrementCompressionDepth } from "./compression-depth-storage";
import {
    clearIndexedMessages,
    deleteIndexedOrdinalRange,
    getDirtyIndexFloor,
    getLastIndexedOrdinal,
    getUndoneIndexBoundary,
    indexMessagesAfterOrdinal,
    indexSingleMessage,
    MessageIndexPageOutdated,
    markMessageIndexDirty,
    messageIndexSkipKey,
    messageIndexUndoRevisionKey,
    readIndexFloor,
    readMessageIndexUndoRevision,
} from "./message-index";
import {
    __resetMessageIndexAsyncForTests,
    forgetDeletedSessionIndex,
    getMessageIndexQueueHeapStats,
    isMessageIndexSearchable,
    isSessionReconciled,
    scheduleClearAndReindex,
    scheduleIncrementalIndex,
    scheduleReconciliation,
} from "./message-index-async";
import { createMessageIndexReconciler } from "./message-index-reconcile-client";
import {
    findKeptOrdinal,
    markMessagesUndone,
    removeUndoneRows,
    type UndoneRemovalProgress,
} from "./message-index-undo";
import { runMigrations } from "./migrations";
import { searchMessageHistory, unifiedSearch } from "./search";
import { initializeDatabase } from "./storage-db";
import { markSessionCleanupPending, retryPendingSessionCleanups } from "./storage-meta-session";
import { deleteSessionScopedRows } from "./storage-session-tables";

const SESSION = "ses-undo";

function message(id: string, ordinal: number, text: string): RawMessage {
    return {
        id,
        ordinal,
        role: ordinal % 2 === 1 ? "user" : "assistant",
        parts: text ? [{ type: "text", text }] : [],
        version: null,
        createdAt: 1_000 + ordinal,
    };
}

/** `m-1 … m-count`; every tenth message has no text, like a tool step. */
const history = (count: number): RawMessage[] =>
    Array.from({ length: count }, (_, i) =>
        message(`m-${i + 1}`, i + 1, (i + 1) % 10 === 0 ? "" : `shared needle${i + 1}`),
    );

/** A host whose messages the test changes, counting how much of it is read. */
function hostOf(initial: RawMessage[]) {
    const host = {
        messages: initial,
        rowsRead: 0,
        ready: true,
        onRead: undefined as ((after: number) => void) | undefined,
        prepare: async () => host.ready,
        getCount: () => host.messages.length,
        readPage: (_session: string, after: number, limit: number, through: number) => {
            host.onRead?.(after);
            const page = host.messages.slice(after, Math.min(after + limit, through));
            host.rowsRead += page.length;
            return page;
        },
    };
    return host;
}

let root: string;
let db: Database;
let other: Database;

/** Messages the search finds on one connection, whatever this process blocks. */
function found(connection: Database, query: string, options = {}): string[] {
    return searchMessageHistory(connection, {
        sessionId: SESSION,
        query,
        probes: [],
        limit: 50,
        collectDiagnostics: false,
        dateRange: null,
        ...options,
    })
        .results.map((hit) => hit.messageId)
        .sort();
}

const count = (table: string, session = SESSION) =>
    (
        db.prepare(`SELECT COUNT(*) AS n FROM ${table} WHERE session_id = ?`).get(session) as {
            n: number;
        }
    ).n;

/**
 * Mark every stored row. A row that is deleted and written again gets the current
 * time, and may get its old FTS rowid back, so only this value tells them apart.
 */
const stampRows = () =>
    db
        .prepare("UPDATE message_history_source SET updated_at = 7 WHERE session_id = ?")
        .run(SESSION);

const storedRows = (through = Number.MAX_SAFE_INTEGER) =>
    db
        .prepare(
            `SELECT source.message_id AS id, source.message_ordinal AS ordinal,
                    source.updated_at AS updatedAt, map.fts_rowid AS ftsRowid, fts.content
             FROM message_history_source AS source
             LEFT JOIN message_fts_rowid_map AS map ON map.session_id = source.session_id
                 AND map.message_ordinal = source.message_ordinal
             LEFT JOIN message_history_fts AS fts ON fts.rowid = map.fts_rowid
             WHERE source.session_id = ? AND source.message_ordinal <= ?
             ORDER BY source.message_ordinal`,
        )
        .all(SESSION, through) as Array<{
        id: string;
        ordinal: number;
        ftsRowid: number | null;
        content: string | null;
    }>;

async function settled(): Promise<void> {
    while (
        getMessageIndexQueueHeapStats().queueLength > 0 ||
        getMessageIndexQueueHeapStats().activeSessionLocks > 0
    )
        await new Promise<void>((resolve) => setTimeout(resolve, 1));
}

/** Let work start that was only just released, before `settled` looks at the queue. */
async function started(): Promise<void> {
    for (let turn = 0; turn < 3; turn++)
        await new Promise<void>((resolve) => setImmediate(resolve));
}

/** Holds work that waits for boot quiet until the test lets it run. */
function holdBootQuiet() {
    const queued: Array<() => void> = [];
    const mock = spyOn(bootQuiet, "scheduleAfterBootQuiet").mockImplementation((work) => {
        queued.push(work);
        return setTimeout(() => {}, 0);
    });
    return {
        queued,
        release() {
            mock.mockRestore();
            for (const work of queued.splice(0)) work();
        },
    };
}

/** Holds the timers of one delay until the test fires them; all others run as usual. */
function holdTimers(delay: number) {
    const held: Array<() => void> = [];
    const schedule = setTimeout;
    const mock = spyOn(globalThis, "setTimeout").mockImplementation(((
        fn: () => void,
        ms?: number,
        ...args: unknown[]
    ) => {
        if (ms !== delay) return schedule(fn, ms, ...args);
        held.push(fn);
        return { unref() {} };
    }) as typeof setTimeout);
    return { held, restore: () => mock.mockRestore() };
}

/** Index and host agree on every id, position and text, and nothing is pending. */
function expectIndexMatches(messages: RawMessage[]): void {
    expect(
        storedRows().map(({ id, ordinal, content }) => ({ id, ordinal, content: content ?? "" })),
    ).toEqual(
        messages.map(({ id, ordinal, parts }) => ({
            id,
            ordinal,
            content: (parts[0] as { text?: string } | undefined)?.text ?? "",
        })),
    );
    expect(count("message_history_fts")).toBe(messages.filter((m) => m.parts.length > 0).length);
    expect(getLastIndexedOrdinal(db, SESSION)).toBe(messages.length);
    expect(getDirtyIndexFloor(db, SESSION)).toBeNull();
    expect(getUndoneIndexBoundary(db, SESSION)).toBeNull();
}

beforeEach(() => {
    bootQuiet.setBootQuietPeriodForTests(null);
    __resetMessageIndexAsyncForTests();
    root = createTestTempDir("undo-index-").dir;
    db = openTestDb(join(root, "context.db"));
    db.exec("PRAGMA journal_mode=WAL");
    initializeDatabase(db);
    db.exec("UPDATE message_fts_rowid_map_backfill_state SET completed = 1");
    other = openTestDb(join(root, "context.db"));
});

afterEach(async () => {
    await settled();
    closeQuietly(other);
    closeQuietly(db);
    __resetMessageIndexAsyncForTests();
    cleanupTestTempDir(root);
});

it.each([
    [100, 100, true],
    [100, 100, false],
    [1, 0, true],
    [0, 0, true],
])("does not write a page copied before another connection finished undoing %i indexed messages to %i (undo revision: %s)", async (indexed, kept, recordsRevision) => {
    const remaining = history(kept);
    if (indexed > 0) indexMessagesAfterOrdinal(db, SESSION, history(indexed), 0);
    const host = hostOf(history(110));
    const read = host.readPage;
    let undone = false;
    host.readPage = (...args) => {
        const page = read(...args);
        if (args[1] === indexed && page.length > 1 && !undone) {
            expect(readIndexFloor(db, SESSION).floor).toBeNull();
            host.messages = remaining;
            markMessagesUndone(other, SESSION, kept);
            expect(removeUndoneRows(other, SESSION).done).toBe(true);
            if (!recordsRevision) {
                // Older plugins change the progress row but don't record an undo revision.
                other
                    .prepare("DELETE FROM schema_migrations_meta WHERE key = ?")
                    .run(messageIndexUndoRevisionKey(SESSION));
            }
            expect(readIndexFloor(db, SESSION).floor).toBeNull();
            if (kept === 0) expect(count("message_history_index")).toBe(0);
            undone = true;
        }
        return page;
    };
    scheduleReconciliation(db, SESSION, host);
    await started();
    await settled();
    expect(undone).toBe(true);
    expect(found(other, "needle109")).toEqual([]);
    expectIndexMatches(remaining);
});

it("stops retrying a page when competing writes never advance the index", async () => {
    const host = hostOf(history(5));
    const retry = holdTimers(1_000);
    let pages = 0;
    host.onRead = () => {
        pages++;
        markMessageIndexDirty(other, SESSION, 1);
    };
    try {
        scheduleReconciliation(db, SESSION, host);
        await started();
        await settled();
        expect(pages).toBe(3);
        expect(retry.held).toHaveLength(1);
        expect(getLastIndexedOrdinal(db, SESSION)).toBe(0);
    } finally {
        retry.restore();
    }
});

it("keeps reconciling when another indexer wins consecutive pages", async () => {
    const messages = history(1_001);
    indexMessagesAfterOrdinal(db, SESSION, messages.slice(0, 1), 0);
    const host = hostOf(messages);
    const read = host.readPage;
    const starts: number[] = [];
    host.readPage = (...args) => {
        const page = read(...args);
        const [, after, limit] = args;
        if (limit === 100) {
            starts.push(after);
            if (starts.length <= 8)
                indexMessagesAfterOrdinal(other, SESSION, page, after, after + page.length);
        }
        return page;
    };
    scheduleReconciliation(db, SESSION, host);
    await started();
    await settled();
    expect(starts).toEqual(Array.from({ length: 10 }, (_, i) => 1 + 100 * i));
    expect(isSessionReconciled(SESSION)).toBe(true);
    expectIndexMatches(messages);
});

it("discards a captured branch before another page read when an undo is still pending", async () => {
    const remaining = history(100);
    indexMessagesAfterOrdinal(db, SESSION, remaining, 0);
    const host = hostOf(history(110));
    let captured = host.messages;
    let captures = 0;
    let oldPageReads = 0;
    host.prepare = async () => {
        captures++;
        captured = host.messages;
        return true;
    };
    host.readPage = (_session, after, limit, through) => {
        const page = captured.slice(after, Math.min(after + limit, through));
        if (captures === 1 && limit > 1 && ++oldPageReads === 1) {
            host.messages = remaining;
            markMessagesUndone(other, SESSION, remaining.length);
            // Leave this boundary pending until the indexer itself handles it.
            expect(getUndoneIndexBoundary(other, SESSION)).toBe(remaining.length);
        }
        return page;
    };

    scheduleReconciliation(db, SESSION, host);
    await started();
    await settled();

    expect(oldPageReads).toBe(1);
    expect(captures).toBeGreaterThan(1);
    expectIndexMatches(remaining);
});

it.each([
    "deletion",
    "pending cleanup sweep",
])("removes a session's undo revision during %s even without an index progress row", (cleanup) => {
    runMigrations(db);
    expect(readMessageIndexUndoRevision(db, SESSION)).toBe(0);
    for (const revision of [1, 2]) {
        markMessagesUndone(other, SESSION, 0);
        expect(removeUndoneRows(other, SESSION).done).toBe(true);
        expect(readMessageIndexUndoRevision(db, SESSION)).toBe(revision);
    }
    expect(count("message_history_index")).toBe(0);
    if (cleanup === "deletion") deleteSessionScopedRows(db, [SESSION]);
    else {
        markSessionCleanupPending(db, SESSION);
        expect(retryPendingSessionCleanups(db)).toEqual({
            attempted: 1,
            cleared: 1,
            failedSessionIds: [],
        });
    }
    expect(readMessageIndexUndoRevision(db, SESSION)).toBe(0);
});

describe("the kept part of an undo", () => {
    it.each([
        ["one message, named by the host", 1, true],
        ["37 messages, named by the host", 37, true],
        ["one message, without a name", 1, false],
        ["900 messages, without a name", 900, false],
    ])("keeps every earlier row: %s", async (_, undone, named) => {
        const before = history(2_000);
        const host = hostOf(before);
        indexMessagesAfterOrdinal(db, SESSION, before, 0);
        const kept = 2_000 - undone;
        stampRows();
        const rows = storedRows(kept);
        host.messages = before.slice(0, kept);
        scheduleClearAndReindex(db, SESSION, host, named ? `m-${kept + 1}` : undefined);
        await settled();
        // Same FTS rowids and stamps: nothing before the undo was touched.
        expect(storedRows()).toEqual(rows);
        expectIndexMatches(host.messages);
        // Single messages, found by doubling and halving, never a page of history.
        expect(host.rowsRead).toBeLessThanOrEqual(2 * Math.ceil(Math.log2(undone + 1)) + 4);
    });

    it("rewrites only what moved when a message in the middle is removed", async () => {
        const before = history(300);
        const host = hostOf(before);
        indexMessagesAfterOrdinal(db, SESSION, before, 0);
        stampRows();
        const rows = storedRows(199);
        host.messages = before
            .filter((entry) => entry.id !== "m-200")
            .map((entry, i) => ({ ...entry, ordinal: i + 1 }));
        scheduleClearAndReindex(db, SESSION, host, "m-200");
        await settled();
        expect(storedRows(199)).toEqual(rows);
        expectIndexMatches(host.messages);
    });

    it("finds the common part of two branches of equal length", async () => {
        const before = history(300);
        const host = hostOf(before);
        indexMessagesAfterOrdinal(db, SESSION, before, 0);
        stampRows();
        const rows = storedRows(180);
        host.messages = before.map((entry) =>
            entry.ordinal <= 180 ? entry : message(`b-${entry.ordinal}`, entry.ordinal, "branch"),
        );
        scheduleClearAndReindex(db, SESSION, host);
        await settled();
        expect(storedRows(180)).toEqual(rows);
        expectIndexMatches(host.messages);
        expect(found(db, "needle181")).toEqual([]);
    });

    it("does not take a position without a message for a common one", async () => {
        // Positions a Pi branch no longer reaches are indexed with an empty id.
        const unreachable = Array.from(
            { length: 5 },
            (_, i): RawMessage => ({ ordinal: i + 1, id: "", role: "system", parts: [] }),
        );
        indexMessagesAfterOrdinal(db, SESSION, [...unreachable, message("m-6", 6, "old")], 0);
        const host = hostOf(
            Array.from({ length: 6 }, (_, i) =>
                message(`x-${i + 1}`, i + 1, `branch word${i + 1}`),
            ),
        );
        scheduleClearAndReindex(db, SESSION, host);
        await settled();
        expect(found(db, "word3")).toEqual(["x-3"]);
        expectIndexMatches(host.messages);
    });

    it("indexes the last kept message again when the undo changed its text", async () => {
        const before = history(5);
        const host = hostOf(before);
        indexMessagesAfterOrdinal(db, SESSION, before, 0);
        host.messages = [...before.slice(0, 3), message("m-4", 4, "shorter now")];
        scheduleClearAndReindex(db, SESSION, host);
        await settled();
        expectIndexMatches(host.messages);
        expect(found(db, "needle4")).toEqual([]);
    });

    it("rebuilds the whole index when no message is in common", async () => {
        const before = history(250);
        const host = hostOf(before);
        indexMessagesAfterOrdinal(db, SESSION, before, 0);
        host.messages = before.map((entry) => message(`x-${entry.ordinal}`, entry.ordinal, "new"));
        scheduleClearAndReindex(db, SESSION, host);
        await settled();
        expect(found(db, "shared")).toEqual([]);
        expectIndexMatches(host.messages);
    });

    it("waits for a branch that cannot be read, and then keeps the common part", async () => {
        const before = history(250);
        const host = hostOf(before);
        indexMessagesAfterOrdinal(db, SESSION, before, 0);
        stampRows();
        const rows = storedRows(180);
        host.messages = before.slice(0, 180);
        host.ready = false;
        scheduleClearAndReindex(db, SESSION, host);
        await settled();
        // Nobody knows yet what is undone, so the search is closed and nothing is deleted.
        expect(isMessageIndexSearchable(SESSION)).toBe(false);
        expect(count("message_history_source")).toBe(250);
        host.ready = true;
        scheduleReconciliation(db, SESSION, host);
        await settled();
        expect(storedRows()).toEqual(rows);
        expectIndexMatches(host.messages);
    });
});

describe("the size of each step", () => {
    it.each([
        ["part of the session", 40],
        ["the whole session", 0],
    ])("deletes at most 100 messages per transaction: %s", (_, kept) => {
        indexMessagesAfterOrdinal(db, SESSION, history(540), 0);
        markMessagesUndone(db, SESSION, kept);
        const left = [count("message_history_source")];
        for (let step = removeUndoneRows(db, SESSION); ; ) {
            left.push(count("message_history_source"));
            if (step.done) break;
            step = removeUndoneRows(db, SESSION, step.progress);
        }
        const deleted = left.slice(1).map((rows, i) => (left[i] as number) - rows);
        expect(Math.max(...deleted)).toBe(100);
        expect(left.at(-1)).toBe(kept);
    });

    it("deletes less when the messages are large", () => {
        const large = "word ".repeat(12_000);
        indexMessagesAfterOrdinal(
            db,
            SESSION,
            Array.from({ length: 12 }, (_, i) => message(`m-${i + 1}`, i + 1, `${large}${i}`)),
            0,
        );
        markMessagesUndone(db, SESSION, 0);
        const step = removeUndoneRows(db, SESSION);
        // Five messages of 60 kB pass the limit of 256 KiB.
        expect(count("message_history_source")).toBe(7);
        expect(step.done).toBe(false);
    });

    it("gives the event loop a turn between two steps without a worker", async () => {
        const before = history(540);
        const host = hostOf(before);
        indexMessagesAfterOrdinal(db, SESSION, before, 0);
        host.messages = before.slice(0, 10);
        const turns: number[] = [];
        let turn = 0;
        let ticking = true;
        const tick = () => {
            turn++;
            if (ticking) setImmediate(tick);
        };
        const transaction = db.transaction.bind(db);
        const log = spyOn(db, "transaction").mockImplementation(((fn: () => void) => {
            turns.push(turn);
            return transaction(fn);
        }) as typeof db.transaction);
        try {
            setImmediate(tick);
            scheduleClearAndReindex(db, SESSION, host, "m-11");
            await settled();
        } finally {
            ticking = false;
            log.mockRestore();
        }
        // One turn never holds more than one step; recording the undo is the first.
        expect(turns.length).toBeGreaterThan(5);
        expect(new Set(turns.slice(1)).size).toBeGreaterThanOrEqual(turns.length - 2);
    });

    it("leaves every deletion to the worker when there is one", async () => {
        const before = history(540);
        const host = hostOf(before);
        indexMessagesAfterOrdinal(db, SESSION, before, 0);
        host.messages = before.slice(0, 10);
        const reconciler = createMessageIndexReconciler(db, () => false);
        const deletions: string[] = [];
        const prepare = db.prepare.bind(db);
        const log = spyOn(db, "prepare").mockImplementation(((sql: string) => {
            if (/^\s*DELETE/i.test(sql)) deletions.push(sql);
            return prepare(sql);
        }) as typeof db.prepare);
        try {
            scheduleClearAndReindex(
                db,
                SESSION,
                { ...host, getCount: () => 10, reconciliationWorker: reconciler },
                "m-11",
            );
            await settled();
        } finally {
            log.mockRestore();
            await reconciler.stop();
        }
        expectIndexMatches(host.messages);
        expect(deletions).toEqual([]);
        expect(reconciler.stats().fallbacks).toBe(0);
    });
});

it("tries a removal again when the worker finds the store busy", async () => {
    const before = history(30);
    const host = hostOf(before);
    indexMessagesAfterOrdinal(db, SESSION, before, 0);
    host.messages = before.slice(0, 20);
    let requests = 0;
    const worker = {
        disposed: false,
        begin() {},
        cancel() {},
        logFallback() {},
        async retire() {},
        page: async () => ({ kind: "unavailable" }),
        removeUndone: async ({ progress }: { progress?: UndoneRemovalProgress }) =>
            ++requests === 1
                ? { kind: "busy" }
                : { kind: "removed", ...removeUndoneRows(db, SESSION, progress) },
    } as unknown as ReturnType<typeof createMessageIndexReconciler>;
    scheduleClearAndReindex(db, SESSION, { ...host, reconciliationWorker: worker }, "m-21");
    await settled();
    expect(requests).toBe(2);
    expectIndexMatches(host.messages);
});

describe("undone text", () => {
    it("is gone from every search on every connection when the event returns", async () => {
        const before = history(120);
        const host = hostOf(before);
        indexMessagesAfterOrdinal(db, SESSION, before, 0);
        // Outside the text the model still sees, so every search variant may return it.
        const range = { from: 0, to: Number.MAX_SAFE_INTEGER };
        const variants = [undefined, 50, 10_000].flatMap((maxOrdinal) =>
            [null, range].flatMap((dateRange) =>
                [false, true].flatMap((includeDroppedTailMessages) =>
                    [[], ["needle119"]].flatMap((probes) =>
                        [false, true].map((collectDiagnostics) => ({
                            maxOrdinal,
                            dateRange,
                            includeDroppedTailMessages,
                            probes,
                            collectDiagnostics,
                        })),
                    ),
                ),
            ),
        );
        expect(found(other, "needle119")).toEqual(["m-119"]);
        const quiet = holdBootQuiet();
        try {
            host.messages = before.slice(0, 100);
            scheduleClearAndReindex(db, SESSION, host, "m-101");
            // Not one row is deleted yet and this process does not block the search,
            // so only the stored mark can hide the undone messages.
            expect(count("message_history_source")).toBe(120);
            expect(isMessageIndexSearchable(SESSION)).toBe(true);
            for (const connection of [db, other])
                for (const variant of variants) {
                    const label = JSON.stringify(variant);
                    expect(found(connection, "needle119", variant), label).toEqual([]);
                    const all = found(connection, "shared", variant);
                    expect(
                        all.filter((id) => Number(id.slice(2)) > 100),
                        label,
                    ).toEqual([]);
                }
            // The kept part answers at once, before anything is deleted or indexed.
            expect(found(db, "needle7")).toEqual(["m-7"]);
            expect(found(other, "needle99")).toEqual(["m-99"]);
            expect(
                renderSearchArchive(other, SESSION, 95, 120, 10_000, true, () => new Map()),
            ).not.toContain("needle119");
        } finally {
            quiet.release();
        }
        await settled();
        expectIndexMatches(host.messages);
    });

    it("is not counted among the hidden matches of a diagnostic search", () => {
        indexMessagesAfterOrdinal(db, SESSION, history(20), 0);
        markMessagesUndone(db, SESSION, 10);
        for (const dateRange of [null, { from: 0, to: Number.MAX_SAFE_INTEGER }])
            expect(
                searchMessageHistory(other, {
                    sessionId: SESSION,
                    query: "shared",
                    probes: [],
                    limit: 50,
                    maxOrdinal: 5,
                    collectDiagnostics: true,
                    dateRange,
                }).suppressedLiveMessageMatches,
            ).toBe(4);
    });

    it("stays hidden in rows that have no entry in the rowid map", () => {
        indexMessagesAfterOrdinal(db, SESSION, history(20), 0);
        db.prepare("DELETE FROM message_fts_rowid_map WHERE session_id = ?").run(SESSION);
        expect(found(other, "needle19")).toEqual(["m-19"]);
        markMessagesUndone(db, SESSION, 10);
        expect(found(other, "needle19")).toEqual([]);
        expect(found(other, "needle9")).toEqual(["m-9"]);
    });

    it("is blocked in this process until an undo without a name is recorded", async () => {
        const before = history(30);
        const host = hostOf(before);
        indexMessagesAfterOrdinal(db, SESSION, before, 0);
        const quiet = holdBootQuiet();
        try {
            host.messages = before.slice(0, 20);
            scheduleClearAndReindex(db, SESSION, host);
            expect(isMessageIndexSearchable(SESSION)).toBe(false);
            expect(found(db, "needle29")).toEqual([]);
            while (!isMessageIndexSearchable(SESSION))
                await new Promise<void>((resolve) => setImmediate(resolve));
            // Recording and removing did not wait for boot quiet. Only the run does.
            while (getMessageIndexQueueHeapStats().activeSessionLocks > 0)
                await new Promise<void>((resolve) => setImmediate(resolve));
            expect(quiet.queued).toHaveLength(1);
            expect(count("message_history_source")).toBe(20);
            expect(found(other, "needle29")).toEqual([]);
            expect(found(other, "needle19")).toEqual(["m-19"]);
        } finally {
            quiet.release();
        }
        await settled();
        expectIndexMatches(host.messages);
    });

    it("gives no text for the vector of a summary that reaches into it", () => {
        indexMessagesAfterOrdinal(db, SESSION, history(30), 0);
        const textOf = (start: number, end: number) =>
            buildCanonicalChunkTextFromFts(other, SESSION, start, end);
        expect(textOf(15, 25)).toContain("needle21");
        markMessagesUndone(db, SESSION, 20);
        expect(textOf(15, 25)).toBeNull();
        expect(textOf(15, 20)).toContain("needle19");
    });

    it("does not come back from a search that began before the undo", async () => {
        const before = history(20);
        const host = hostOf(before);
        indexMessagesAfterOrdinal(db, SESSION, before, 0);
        const results = await unifiedSearch(db, SESSION, "/project", "needle19", {
            sources: ["message"],
            embeddingEnabled: false,
            measurementDisabled: true,
            searchMessageHistory: async (request) => {
                const outcome = searchMessageHistory(db, request);
                expect(outcome.results).toHaveLength(1);
                host.messages = before.slice(0, 10);
                scheduleClearAndReindex(db, SESSION, host, "m-11");
                return outcome;
            },
        });
        expect(results).toEqual([]);
    });
});

describe("an interrupted undo", () => {
    /** Forget everything this process knows, as a crash does. */
    function restart(): void {
        __resetMessageIndexAsyncForTests();
        closeQuietly(db);
        db = openTestDb(join(root, "context.db"));
    }

    it.each([0, 1, 2, 3])("continues after a crash behind step %i", async (steps) => {
        const before = history(300);
        const host = hostOf(before);
        indexMessagesAfterOrdinal(db, SESSION, before, 0);
        stampRows();
        const rows = storedRows(50);
        markMessagesUndone(db, SESSION, 50);
        for (let step = 0; step < steps; step++) removeUndoneRows(db, SESSION);
        restart();
        expect(getUndoneIndexBoundary(db, SESSION)).toBe(steps === 3 ? null : 50);
        expect(found(db, "needle299")).toEqual([]);
        expect(found(db, "needle49")).toEqual(["m-49"]);
        host.messages = [...before.slice(0, 50), message("late", 51, "late words")];
        scheduleReconciliation(db, SESSION, host);
        await settled();
        expect(storedRows(50)).toEqual(rows);
        expectIndexMatches(host.messages);
    });

    it("is found at the next start when the crash came before the record", async () => {
        const before = history(300);
        const host = hostOf(before);
        indexMessagesAfterOrdinal(db, SESSION, before, 0);
        stampRows();
        const rows = storedRows(120);
        restart();
        // New messages reach past the old end, so the counts alone show nothing.
        host.messages = before.map((entry) =>
            entry.ordinal <= 120 ? entry : message(`n-${entry.ordinal}`, entry.ordinal, "newer"),
        );
        scheduleReconciliation(db, SESSION, host);
        await settled();
        expect(storedRows(120)).toEqual(rows);
        expectIndexMatches(host.messages);
    });

    it("leaves the index alone when another store has nothing or less of the session", async () => {
        const before = history(30);
        indexMessagesAfterOrdinal(db, SESSION, before, 0);
        for (const older of [[], before.slice(0, 12)]) {
            restart();
            scheduleReconciliation(db, SESSION, hostOf(older));
            await settled();
            expectIndexMatches(before);
        }
    });

    it("follows a host that has another history of the session", async () => {
        // An index whose end is not the host's could never take up a new message.
        const before = history(30);
        indexMessagesAfterOrdinal(db, SESSION, before, 0);
        restart();
        const other = [message("unrelated", 1, "else")];
        scheduleReconciliation(db, SESSION, hostOf(other));
        await settled();
        expectIndexMatches(other);
    });

    it.each([
        ["recorded at the event", "m-21"],
        ["of a message the index does not know", "never-indexed"],
    ])("asks a source again that was not ready: an undo %s", async (_, removed) => {
        const before = history(30);
        const host = hostOf(before);
        indexMessagesAfterOrdinal(db, SESSION, before, 0);
        host.messages = [...before.slice(0, 20), message("next", 21, "fresh words")];
        host.ready = false;
        const minute = holdTimers(60_000);
        try {
            scheduleClearAndReindex(db, SESSION, host, removed);
            await settled();
            expect(found(db, "fresh")).toEqual([]);
            expect(minute.held).toHaveLength(1);
            host.ready = true;
            // Nothing else touches the session: only the retry can finish the work.
            for (const fire of minute.held.splice(0)) fire();
            await settled();
        } finally {
            minute.restore();
        }
        expect(found(db, "fresh")).toEqual(["next"]);
        expectIndexMatches(host.messages);
    });

    it("tries again by itself when the store stays busy while it is recorded", async () => {
        const before = history(30);
        const host = hostOf(before);
        indexMessagesAfterOrdinal(db, SESSION, before, 0);
        host.messages = before.slice(0, 20);
        const second = holdTimers(1_000);
        try {
            other.exec("BEGIN IMMEDIATE");
            try {
                scheduleClearAndReindex(db, SESSION, host, "m-21");
                await settled();
                expect(isMessageIndexSearchable(SESSION)).toBe(false);
            } finally {
                other.exec("ROLLBACK");
            }
            // One attempt right after the event, and one in the run that follows an undo.
            expect(second.held).toHaveLength(2);
            for (const fire of second.held.splice(0)) fire();
            await settled();
        } finally {
            second.restore();
        }
        expect(found(db, "needle19")).toEqual(["m-19"]);
        expectIndexMatches(host.messages);
    });

    it("is recorded later when the store is busy at the event", async () => {
        const before = history(30);
        const host = hostOf(before);
        indexMessagesAfterOrdinal(db, SESSION, before, 0);
        host.messages = before.slice(0, 20);
        other.exec("BEGIN IMMEDIATE");
        try {
            scheduleClearAndReindex(db, SESSION, host, "m-21");
            expect(getUndoneIndexBoundary(db, SESSION)).toBeNull();
            // Nothing durable hides the text yet, so this process must not search it.
            expect(isMessageIndexSearchable(SESSION)).toBe(false);
        } finally {
            other.exec("ROLLBACK");
        }
        await settled();
        expect(isMessageIndexSearchable(SESSION)).toBe(true);
        expectIndexMatches(host.messages);
    });
});

describe("what an undo removes besides the rows", () => {
    it("limits skip keys, unmapped rows and compression depth to the removed part", async () => {
        const large = "word ".repeat(14_000);
        const before = history(40).map((entry) =>
            entry.ordinal === 5 || entry.ordinal === 35
                ? message(entry.id, entry.ordinal, large)
                : entry,
        );
        const host = hostOf(before);
        indexMessagesAfterOrdinal(db, SESSION, before, 0);
        // A session whose id continues this one must keep everything.
        const neighbour = `${SESSION}-2`;
        indexMessagesAfterOrdinal(db, neighbour, before, 0);
        incrementCompressionDepth(db, SESSION, 1, 40);
        incrementCompressionDepth(db, neighbour, 1, 40);
        // An interrupted indexing left this key without a source row.
        db.prepare("INSERT INTO schema_migrations_meta(key,value) VALUES (?,?)").run(
            messageIndexSkipKey(SESSION, "m-41"),
            JSON.stringify({ reason: "oversized", ordinal: 41, complete: false }),
        );
        // Rows from before the rowid map: the backfill has not reached them.
        db.prepare("DELETE FROM message_fts_rowid_map WHERE message_ordinal IN (3, 33)").run();
        db.exec(
            "UPDATE message_fts_rowid_map_backfill_state SET completed = 0, watermark_rowid = 0",
        );
        const skips = () =>
            (
                db
                    .prepare(
                        "SELECT key FROM schema_migrations_meta WHERE key LIKE 'message_index_%' ORDER BY key",
                    )
                    .all() as Array<{ key: string }>
            ).map((row) => row.key);

        host.messages = before.slice(0, 30);
        scheduleClearAndReindex(db, SESSION, host, "m-31");
        await settled();

        expect(skips()).toEqual(
            [
                messageIndexSkipKey(SESSION, "m-5"),
                messageIndexSkipKey(neighbour, "m-35"),
                messageIndexSkipKey(neighbour, "m-5"),
                messageIndexUndoRevisionKey(SESSION),
            ].sort(),
        );
        const depths = (session: string) =>
            db
                .prepare(
                    "SELECT MAX(message_ordinal) AS last, COUNT(*) AS n FROM compression_depth WHERE session_id = ?",
                )
                .get(session) as { last: number; n: number };
        expect(depths(SESSION)).toEqual({ last: 30, n: 30 });
        expect(depths(neighbour)).toEqual({ last: 40, n: 40 });
        const ordinals = (session: string) =>
            (
                db
                    .prepare(
                        "SELECT CAST(message_ordinal AS INTEGER) AS ordinal FROM message_history_fts WHERE session_id = ? ORDER BY ordinal",
                    )
                    .all(session) as Array<{ ordinal: number }>
            ).map((row) => row.ordinal);
        const indexed = (last: number) =>
            Array.from({ length: last }, (_, i) => i + 1).filter(
                (ordinal) => ordinal % 10 !== 0 && ordinal !== 5 && ordinal !== 35,
            );
        expect(ordinals(SESSION)).toEqual(indexed(30));
        expect(ordinals(neighbour)).toEqual(indexed(40));
        expect(count("message_history_source", neighbour)).toBe(40);
    });
});

it("a full clear also drops the mark of an unfinished undo", () => {
    indexMessagesAfterOrdinal(db, SESSION, history(30), 0);
    markMessagesUndone(db, SESSION, 10);
    clearIndexedMessages(db, SESSION);
    // The session starts over: every message is written and found again.
    const again = history(30);
    indexMessagesAfterOrdinal(db, SESSION, again, 0);
    expect(found(other, "needle29")).toEqual(["m-29"]);
    expectIndexMatches(again);
});

describe("the order with other work", () => {
    it("keeps an earlier undo that could not be recorded when a later one is", async () => {
        const before = history(30);
        const host = hostOf(before);
        indexMessagesAfterOrdinal(db, SESSION, before, 0);
        host.messages = before.slice(0, 10);
        other.exec("BEGIN IMMEDIATE");
        try {
            scheduleClearAndReindex(db, SESSION, host, "m-11");
        } finally {
            other.exec("ROLLBACK");
        }
        scheduleClearAndReindex(db, SESSION, host, "m-25");
        // The store now hides message 25 and later. Message 15 is undone as well, and
        // only this process knows about it.
        expect(found(db, "needle15")).toEqual([]);
        await settled();
        expect(found(db, "needle9")).toEqual(["m-9"]);
        expectIndexMatches(host.messages);
    });

    it("reads the newest history when a second undo joins a waiting one", async () => {
        const before = history(30);
        indexMessagesAfterOrdinal(db, SESSION, before, 0);
        // Pi hands over the branch it had at each event, so the first one is outdated.
        const first = hostOf(before.slice(0, 20));
        const last = hostOf([...before.slice(0, 10), message("next", 11, "fresh words")]);
        const quiet = holdBootQuiet();
        try {
            scheduleClearAndReindex(db, SESSION, first, "m-21");
            scheduleClearAndReindex(db, SESSION, last, "m-11");
            expect(quiet.queued).toHaveLength(1);
        } finally {
            quiet.release();
        }
        await started();
        await settled();
        expect(first.rowsRead).toBe(0);
        expectIndexMatches(last.messages);
    });

    it.each([
        ["while a page is read", false],
        ["between two pages", true],
    ])("finishes an undo that another process records %s", async (_, between) => {
        const before = history(300);
        const host = hostOf(before);
        const undo = () => {
            host.messages = before.map((entry) =>
                entry.ordinal <= 50 ? entry : message(`n-${entry.ordinal}`, entry.ordinal, "newer"),
            );
            markMessagesUndone(other, SESSION, 50);
        };
        let reads = 0;
        host.onRead = (after) => {
            // An undo that is never noticed would have its pages refused for ever.
            if (++reads > 20) throw new Error("the same page is read again and again");
            if (reads !== 2) return;
            expect(after).toBe(100);
            // The page is written in this turn; the turn after it belongs to other work.
            if (between) setImmediate(undo);
            else undo();
        };
        scheduleReconciliation(db, SESSION, host);
        await settled();
        expect(found(other, "needle51")).toEqual([]);
        expectIndexMatches(host.messages);
    });

    it("goes on from the old position when the index had not reached the undo yet", async () => {
        const before = history(30);
        indexMessagesAfterOrdinal(db, SESSION, before, 0);
        // A repair is under way: rows exist up to 30, checked only up to 10, and
        // message 15 is still missing.
        db.prepare(
            "UPDATE message_history_index SET last_indexed_ordinal = 10 WHERE session_id = ?",
        ).run(SESSION);
        deleteIndexedOrdinalRange(db, SESSION, 15, 15);
        const host = hostOf(before.slice(0, 20));
        scheduleClearAndReindex(db, SESSION, host, "m-21");
        await settled();
        expect(found(db, "needle15")).toEqual(["m-15"]);
        expectIndexMatches(host.messages);
    });

    it("handles an undo during a running rebuild", async () => {
        const before = history(450);
        const host = hostOf(before);
        let undone = false;
        host.onRead = (after) => {
            if (after < 200 || undone) return;
            undone = true;
            host.messages = before.slice(0, 150);
            scheduleClearAndReindex(db, SESSION, host, "m-151");
        };
        scheduleReconciliation(db, SESSION, host);
        await settled();
        expect(undone).toBe(true);
        expectIndexMatches(host.messages);
    });

    it("lowers the mark when a second undo lands during the removal of the first", async () => {
        const before = history(500);
        const host = hostOf(before);
        indexMessagesAfterOrdinal(db, SESSION, before, 0);
        stampRows();
        const rows = storedRows(20);
        const quiet = holdBootQuiet();
        host.messages = before.slice(0, 300);
        scheduleClearAndReindex(db, SESSION, host, "m-301");
        const first = removeUndoneRows(db, SESSION);
        host.messages = before.slice(0, 20);
        scheduleClearAndReindex(db, SESSION, host, "m-21");
        // The first removal goes on in another process with the position it had.
        const second = removeUndoneRows(other, SESSION, first.progress);
        expect(second.progress?.boundary).toBe(20);
        expect(found(other, "needle21")).toEqual([]);
        // A late event for a message above the mark must not raise it again.
        scheduleClearAndReindex(db, SESSION, host, "m-450");
        expect(getUndoneIndexBoundary(db, SESSION)).toBe(20);
        quiet.release();
        await settled();
        expect(storedRows(20)).toEqual(rows);
        expectIndexMatches(host.messages);
    });

    it("refuses a page read before an undo that a standing mark covers", () => {
        indexMessagesAfterOrdinal(db, SESSION, history(11), 0);
        // A rewind that was waiting before keeps its place, so the floor alone says nothing.
        markMessageIndexDirty(db, SESSION, 1);
        markMessagesUndone(other, SESSION, 5);
        // New messages arrive behind the first undo, then the person undoes some of them.
        const stamp = {
            ...readIndexFloor(db, SESSION),
            undoRevision: readMessageIndexUndoRevision(db, SESSION),
        };
        const page = history(11);
        markMessagesUndone(other, SESSION, 7);
        expect(getUndoneIndexBoundary(db, SESSION)).toBe(5);
        while (!removeUndoneRows(other, SESSION).done);

        const { undoRevision, ...olderVersion } = stamp;
        for (const seen of [stamp, { ...readIndexFloor(db, SESSION), undoRevision }, olderVersion])
            expect(() => indexMessagesAfterOrdinal(db, SESSION, page, 0, 11, seen)).toThrow(
                MessageIndexPageOutdated,
            );
        expect(found(db, "needle8")).toEqual([]);
        expect(found(db, "needle6")).toEqual([]);

        indexMessagesAfterOrdinal(db, SESSION, history(7), 0, 7, {
            ...readIndexFloor(db, SESSION),
            undoRevision: readMessageIndexUndoRevision(db, SESSION),
        });
        expect(found(db, "needle7")).toEqual(["m-7"]);
        expect(found(db, "needle8")).toEqual([]);
    });

    it("hides an undo right after a start and deletes it after boot quiet", async () => {
        const before = history(30);
        const host = hostOf(before);
        indexMessagesAfterOrdinal(db, SESSION, before, 0);
        const quiet = holdBootQuiet();
        host.messages = before.slice(0, 20);
        scheduleClearAndReindex(db, SESSION, host, "m-21");
        // A turn that touches the session now must not certify the old index.
        scheduleReconciliation(db, SESSION, host);
        expect(getUndoneIndexBoundary(db, SESSION)).toBe(20);
        expect(quiet.queued).toHaveLength(1);
        expect(count("message_history_source")).toBe(30);
        quiet.release();
        await settled();
        expectIndexMatches(host.messages);
    });

    it("never writes a new message over an undone one", async () => {
        const before = history(300);
        const host = hostOf(before);
        indexMessagesAfterOrdinal(db, SESSION, before, 0);
        markMessagesUndone(db, SESSION, 100);
        const next = message("next", 101, "fresh words");
        // Another process whose host already has the next message.
        expect(indexSingleMessage(other, SESSION, next)).toBe(false);
        indexMessagesAfterOrdinal(other, SESSION, [next], 100, 101);
        expect(getLastIndexedOrdinal(db, SESSION)).toBe(100);
        expect(count("message_history_source")).toBe(300);
        // The same message arrives here while the removal still runs.
        host.messages = [...before.slice(0, 100), next];
        scheduleReconciliation(db, SESSION, host);
        scheduleIncrementalIndex(db, SESSION, "next", next);
        await settled();
        expectIndexMatches(host.messages);
        expect(found(other, "fresh")).toEqual(["next"]);
    });

    it("still accepts an edit of a kept message while the removal waits", () => {
        indexMessagesAfterOrdinal(db, SESSION, history(30), 0);
        markMessagesUndone(db, SESSION, 20);
        expect(indexSingleMessage(other, SESSION, message("m-7", 7, "edited words"))).toBe(true);
        expect(found(db, "edited")).toEqual(["m-7"]);
        expect(found(db, "needle7")).toEqual([]);
    });

    it("keeps an older repair position below the undo", () => {
        indexMessagesAfterOrdinal(db, SESSION, history(30), 0);
        markMessageIndexDirty(db, SESSION, 8);
        markMessagesUndone(db, SESSION, 20);
        while (!removeUndoneRows(db, SESSION).done);
        expect(getDirtyIndexFloor(db, SESSION)).toBe(8);
        expect(getLastIndexedOrdinal(db, SESSION)).toBe(20);
        expect(count("message_history_source")).toBe(20);
    });

    it("stops when the session is deleted and leaves nothing behind", async () => {
        runMigrations(db);
        const before = history(300);
        const host = hostOf(before);
        indexMessagesAfterOrdinal(db, SESSION, before, 0);
        const quiet = holdBootQuiet();
        host.messages = before.slice(0, 100);
        scheduleClearAndReindex(db, SESSION, host, "m-101");
        removeUndoneRows(db, SESSION);
        forgetDeletedSessionIndex(SESSION);
        db.transaction(() => deleteSessionScopedRows(db, [SESSION])).immediate();
        const read = host.rowsRead;
        quiet.release();
        // The queue is already empty, so let the released work start before looking.
        await started();
        await settled();
        expect(host.rowsRead).toBe(read);
        for (const table of [
            "message_history_fts",
            "message_history_source",
            "message_history_index",
        ])
            expect(count(table)).toBe(0);
        // The same id can come back by an import and must start fully visible.
        expect(getUndoneIndexBoundary(db, SESSION)).toBeNull();
    });
});

it("finds the kept end with a logarithmic number of reads", () => {
    const before = history(4_000);
    indexMessagesAfterOrdinal(db, SESSION, before, 0);
    for (const kept of [0, 1, 17, 2_048, 3_999, 4_000]) {
        let reads = 0;
        const at = (_id: string, ordinal: number) => {
            reads++;
            return ordinal <= kept;
        };
        expect(findKeptOrdinal(db, SESSION, 4_000, at)).toBe(kept);
        expect(reads).toBeLessThanOrEqual(26);
    }
});
