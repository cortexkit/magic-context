/// <reference types="bun-types" />

import { afterEach, beforeEach, describe, expect, it, spyOn } from "bun:test";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import type { RawMessage } from "../../hooks/magic-context/read-session-raw";
import { setBootQuietPeriodForTests } from "../../plugin/boot-quiet";
import type { Database } from "../../shared/sqlite";
import { canCountFileReads } from "../../shared/sqlite-read-count-test-support";
import { openTestDatabase, openTestDb } from "../../shared/test-db";
import { cleanupTestTempDir, createTestTempDir } from "../../shared/test-temp-dir";
import { renderSearchArchive } from "../../tools/ctx-expand/search-archive";
import { createV2RawMessageReader } from "../../v2/hooks/store";
import { V2StoreReader } from "../../v2/store-reader";
import { getMessageFtsRowidMapBackfillProgress } from "./message-fts-rowid-map";
import {
    getDirtyIndexFloor,
    indexMessagesAfterOrdinal,
    indexSingleMessage,
    MESSAGE_INDEX_MAX_FTS_BYTES,
} from "./message-index";
import {
    __resetMessageIndexAsyncForTests,
    clearSessionTracking,
    getMessageIndexQueueHeapStats,
    indexSingleMessageOffThread,
    scheduleClearAndReindex,
    scheduleIncrementalIndex,
    scheduleReconciliation,
} from "./message-index-async";
import { createMessageIndexReconciler } from "./message-index-reconcile-client";
import {
    markMessagesUndone,
    removeUndoneRows,
    type UndoneRemovalProgress,
} from "./message-index-undo";
import { searchMessageHistory } from "./search";

/*
 * What the message index must hold, checked where the existing tests of undo and
 * edits do not look. Each test fails on the version it was written for.
 */

const SESSION = "ses-check";
const OTHER = "ses-neighbour";
const MESSAGES = 230;

let root: string;
let db: Database;

const oldText = (ordinal: number) => `secretword${ordinal} as first written`;

function message(ordinal: number, text = oldText(ordinal), version: number | null = 1): RawMessage {
    return {
        id: `m-${ordinal}`,
        ordinal,
        role: ordinal % 2 === 1 ? "user" : "assistant",
        parts: text ? [{ type: "text", text }] : [],
        version,
        createdAt: 1_000 + ordinal,
    };
}

const edited = (ordinal: number) => message(ordinal, `edited ${ordinal}`, 2);
const history = (count = MESSAGES) => Array.from({ length: count }, (_, i) => message(i + 1));

/** A host store that already holds the given edits. */
function hostWith(edits: number[], count = MESSAGES) {
    const messages = history(count).map((entry) =>
        edits.includes(entry.ordinal) ? edited(entry.ordinal) : entry,
    );
    const host = {
        pagesRead: 0,
        getCount: () => messages.length,
        readPage: (_session: string, after: number, limit: number, through: number) => {
            // Finding the last common message reads one message at a time; count only pages.
            if (limit > 1) host.pagesRead++;
            return messages.slice(after, Math.min(after + limit, through));
        },
    };
    return host;
}

/** Ids that the search used by the agent returns for one word. */
function found(word: string, sessionId = SESSION): string[] {
    return searchMessageHistory(db, {
        sessionId,
        query: word,
        probes: [],
        limit: 50,
        collectDiagnostics: false,
        dateRange: null,
    }).results.map((hit) => hit.messageId);
}

async function settled(): Promise<void> {
    while (
        getMessageIndexQueueHeapStats().queueLength > 0 ||
        getMessageIndexQueueHeapStats().activeSessionLocks > 0
    )
        await new Promise<void>((resolve) => setTimeout(resolve, 1));
}

/** Everything a running host does for a session that is touched again. */
async function touchAgain(host: ReturnType<typeof hostWith>): Promise<void> {
    scheduleReconciliation(db, SESSION, host);
    await settled();
}

/** Forget all that the process knows, as a crash does, and open the chat again. */
async function restart(host: ReturnType<typeof hostWith>): Promise<void> {
    __resetMessageIndexAsyncForTests();
    await touchAgain(host);
}

beforeEach(async () => {
    setBootQuietPeriodForTests(null);
    __resetMessageIndexAsyncForTests();
    root = createTestTempDir("index-check-").dir;
    db = await openTestDatabase(join(root, "context.db"));
    db.exec("UPDATE message_fts_rowid_map_backfill_state SET completed = 1");
    indexMessagesAfterOrdinal(db, SESSION, history(), 0);
});

afterEach(async () => {
    clearSessionTracking(SESSION);
    __resetMessageIndexAsyncForTests();
    db.close();
    cleanupTestTempDir(root);
});

describe("an edited message is not findable with its old text", () => {
    it("when it is edited again while its last edit is being written", async () => {
        let text = "firstedit words";
        const readOne = () => {
            const read = message(5, text, 2);
            if (text.startsWith("firstedit"))
                // The host stores a second edit and announces it. The first one has
                // been read, and a worker is about to write it.
                queueMicrotask(() => {
                    text = "secondedit words";
                    scheduleIncrementalIndex(db, SESSION, "m-5", readOne);
                });
            return read;
        };
        scheduleIncrementalIndex(db, SESSION, "m-5", readOne);
        await settled();
        await touchAgain(hostWith([]));
        expect(text).toStartWith("secondedit");
        expect(found("firstedit")).toEqual([]);
        expect(found("secondedit")).toEqual(["m-5"]);
    });

    it("when the process stops before the edit is written", async () => {
        scheduleIncrementalIndex(db, SESSION, "m-5", () => edited(5));
        // Inside the 100 ms settle window nothing about the edit is stored yet.
        await restart(hostWith([5]));
        expect(found("secretword5")).toEqual([]);
    });

    it("when it gets a text back that it had before, without a version", async () => {
        for (const text of ["alphaword", "betaword", "alphaword"]) {
            scheduleIncrementalIndex(db, SESSION, "m-5", () => message(5, text, null));
            await settled();
        }
        expect(found("betaword")).toEqual([]);
        expect(found("alphaword")).toEqual(["m-5"]);
    });

    it("when a failed edit is recorded while another process writes an earlier one", async () => {
        const other = openTestDb(join(root, "context.db"));
        try {
            // Process A edits message 50. Between its two transactions, process B marks
            // its own edit of message 120 as unwritten, fails to write it and stops.
            const exec = db.exec.bind(db);
            const begin = spyOn(db, "exec").mockImplementation(((sql: string) => {
                if (sql === "BEGIN IMMEDIATE") {
                    begin.mockRestore();
                    const otherExec = other.exec.bind(other);
                    other.exec = ((statement: string) => {
                        if (statement === "BEGIN IMMEDIATE") throw new Error("database is locked");
                        return otherExec(statement);
                    }) as typeof other.exec;
                    expect(() => indexSingleMessage(other, SESSION, edited(120))).toThrow("locked");
                }
                return exec(sql);
            }) as typeof db.exec);
            expect(indexSingleMessage(db, SESSION, edited(50))).toBe(true);
        } finally {
            other.close();
        }
        await restart(hostWith([50, 120]));
        expect(found("secretword120")).toEqual([]);
    });
});

describe("rows of older versions", () => {
    // Messages indexed before v0.33 have no row in message_history_source.
    const forgetSources = (through: number) =>
        db
            .prepare(
                "DELETE FROM message_history_source WHERE session_id = ? AND message_ordinal <= ?",
            )
            .run(SESSION, through);

    it.each([
        ["an undo of later messages", 220],
        ["leaving the chat", MESSAGES],
    ])("an edit of a message without a recorded source survives %s", async (_, count) => {
        forgetSources(200);
        const host = hostWith([5], count);
        scheduleIncrementalIndex(db, SESSION, "m-5", () => edited(5));
        if (count < MESSAGES) scheduleClearAndReindex(db, SESSION, host, `m-${count + 1}`);
        else {
            clearSessionTracking(SESSION);
            scheduleReconciliation(db, SESSION, host);
        }
        await settled();
        expect(found("secretword5")).toEqual([]);
        expect(found("edited")).toEqual(["m-5"]);
    });

    it("a search row that v0.49.160 left behind a recorded edit is replaced", async () => {
        // A repair of v0.49.160 rewrote only its first page. For a later message it
        // stored the new source, but kept the search row with the old text.
        indexSingleMessage(db, SESSION, edited(205));
        db.prepare(
            "UPDATE message_history_fts SET content = ? WHERE session_id = ? AND message_id = ?",
        ).run(oldText(205), SESSION, "m-205");
        const host = hostWith([205]);
        await restart(host);
        // The host announces the message again, too.
        scheduleIncrementalIndex(db, SESSION, "m-205", () => edited(205));
        await settled();
        await touchAgain(host);
        expect(found("secretword205")).toEqual([]);
    });

    describe("a second search row of one message", () => {
        beforeEach(() => {
            // Up to v0.49.160 a live write of a message without a source added a
            // second row and moved the rowid map to it. Nothing refers to the first.
            db.prepare(
                "UPDATE message_fts_rowid_map SET fts_rowid = ? WHERE session_id = ? AND message_ordinal = 205",
            ).run(
                (
                    db
                        .prepare(
                            `INSERT INTO message_history_fts (session_id, message_ordinal, message_id, role, content)
                             VALUES (?, 205, 'm-205', 'user', ?)`,
                        )
                        .run(SESSION, oldText(205)) as { lastInsertRowid: number | bigint }
                ).lastInsertRowid,
                SESSION,
            );
        });

        it("goes with an edit", async () => {
            expect(await indexSingleMessageOffThread(db, SESSION, edited(205))).toBe(true);
            await restart(hostWith([205]));
            expect(found("secretword205")).toEqual([]);
        });

        it("goes with an undo", async () => {
            scheduleClearAndReindex(db, SESSION, hostWith([], 200), "m-201");
            expect(found("secretword205")).toEqual([]);
            await settled();
            expect(found("secretword205")).toEqual([]);
        });
    });
});

describe("an undo leaves everything else alone", () => {
    it("keeps another chat's messages while old rows have no map yet", () => {
        // An update from before v0.41.2: the backfill of the rowid map has not reached
        // this chat's newest rows. New rows are mapped when they are written.
        db.exec(
            "UPDATE message_fts_rowid_map_backfill_state SET completed = 0, watermark_rowid = 0",
        );
        expect(getMessageFtsRowidMapBackfillProgress(db).completed).toBe(false);
        markMessagesUndone(db, SESSION, 10);
        let progress: UndoneRemovalProgress | undefined;
        do progress = removeUndoneRows(db, SESSION, progress).progress;
        while (progress?.stage === "unmapped");
        // Before the next step another chat is indexed. SQLite gives it the freed rowids.
        const neighbours = history(200).map((entry) => ({ ...entry, id: `n-${entry.ordinal}` }));
        indexMessagesAfterOrdinal(db, OTHER, neighbours, 0);
        const rows = () =>
            (
                db
                    .prepare("SELECT COUNT(*) AS n FROM message_history_fts WHERE session_id = ?")
                    .get(OTHER) as { n: number }
            ).n;
        expect(rows()).toBe(200);
        while (!removeUndoneRows(db, SESSION, progress).done);
        expect(rows()).toBe(200);
    });

    it("keeps the messages in front of a branch that no longer reaches them", async () => {
        // A Pi branch can lose its first messages. Their positions come back without an
        // id, and only the index still has their text. Here 1 to 100 are unreachable,
        // 102 is the last common message and 103 to 230 belong to the old branch.
        const slot = (ordinal: number): RawMessage => ({
            ordinal,
            id: "",
            role: "system",
            parts: [],
        });
        const messages = history().map((entry) =>
            entry.ordinal <= 100
                ? slot(entry.ordinal)
                : entry.ordinal <= 102
                  ? entry
                  : { ...message(entry.ordinal, "new branch"), id: `b-${entry.ordinal}` },
        );
        scheduleClearAndReindex(db, SESSION, {
            getCount: () => messages.length,
            readPage: (_session, after, limit, through) =>
                messages.slice(after, Math.min(after + limit, through)),
        });
        await settled();
        expect(found("secretword104")).toEqual([]);
        expect(found("secretword102")).toEqual(["m-102"]);
        expect(found("secretword50")).toEqual(["m-50"]);
    });
});

it("a successful edit of a large message leaves no repair of the whole chat behind", async () => {
    const large = "large ".repeat(MESSAGE_INDEX_MAX_FTS_BYTES / 6 + 1);
    await indexSingleMessageOffThread(db, SESSION, message(5, large, 2));
    expect(found("secretword5")).toEqual([]);
    expect(getDirtyIndexFloor(db, SESSION)).toBeNull();
});

it("ctx_expand gives no undone text while the undo waits for a busy store", async () => {
    const other = openTestDb(join(root, "context.db"));
    const archive = () =>
        renderSearchArchive(db, SESSION, 205, 205, 10_000, true, () => new Map()) ?? "";
    try {
        expect(archive()).toContain("secretword205");
        other.exec("BEGIN IMMEDIATE");
        scheduleClearAndReindex(db, SESSION, hostWith([], 200), "m-201");
        // Search is closed for this chat until the undo is recorded.
        expect(found("secretword205")).toEqual([]);
        expect(archive()).not.toContain("secretword205");
    } finally {
        other.exec("ROLLBACK");
        other.close();
    }
});

describe("the serving thread during an undo", () => {
    it("deletes no search row on OpenCode 1", async () => {
        // OpenCode 1 and Pi hand in a source without a reconciliation worker.
        const host = hostWith([], 20);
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
                Object.assign(() => [], host),
                "m-21",
            );
            await settled();
        } finally {
            log.mockRestore();
        }
        expect(found("secretword19")).toEqual(["m-19"]);
        expect(deletions).toEqual([]);
    });

    it.skipIf(!canCountFileReads)(
        "does not walk a long OpenCode 2 chat when the undone message was not indexed yet",
        async () => {
            const count = 20_000;
            const path = join(root, "opencode2.db");
            const raw = openTestDb(path);
            raw.exec(`PRAGMA journal_mode=WAL;
                CREATE TABLE session_message (id TEXT PRIMARY KEY, session_id TEXT, type TEXT, seq INTEGER, time_created INTEGER, data TEXT);
                CREATE INDEX session_message_seq ON session_message(session_id,seq);`);
            const messages = Array.from({ length: count }, (_, i) =>
                message(i + 1, `${oldText(i + 1)} ${"filler ".repeat(100)}`.trim(), null),
            );
            raw.transaction(() => {
                const insert = raw.prepare("INSERT INTO session_message VALUES (?,?,?,?,?,?)");
                for (const { id, ordinal, role, parts } of messages)
                    insert.run(
                        id,
                        SESSION,
                        role,
                        ordinal,
                        ordinal,
                        JSON.stringify(role === "user" ? parts[0] : { content: parts }),
                    );
            })();
            for (let from = 0; from < count; from += 1_000)
                indexMessagesAfterOrdinal(
                    db,
                    SESSION,
                    messages.slice(from, from + 1_000),
                    from,
                    from + 1_000,
                );
            const worker = createMessageIndexReconciler(db, () => false);
            const pagesRead = () =>
                Number(/^syscr: (\d+)$/m.exec(readFileSync("/proc/self/io", "utf8"))?.[1]);
            try {
                const before = pagesRead();
                // The user sent message 20001 and took it back before it was indexed.
                scheduleClearAndReindex(
                    db,
                    SESSION,
                    {
                        ...createV2RawMessageReader(() => new V2StoreReader(path), path),
                        reconciliationWorker: worker,
                    },
                    `m-${count + 1}`,
                );
                await settled();
                expect(pagesRead() - before).toBeLessThan(2_000);
            } finally {
                await worker.stop();
                raw.close();
            }
        },
        60_000,
    );
});
