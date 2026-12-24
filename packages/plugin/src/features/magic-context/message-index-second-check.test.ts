/// <reference types="bun-types" />

import { afterEach, beforeEach, describe, expect, it, spyOn } from "bun:test";
import { join } from "node:path";
import type { RawMessage } from "../../hooks/magic-context/read-session-raw";
import * as bootQuiet from "../../plugin/boot-quiet";
import type { Database } from "../../shared/sqlite";
import { closeQuietly } from "../../shared/sqlite-helpers";
import { openTestDatabase, openTestDb } from "../../shared/test-db";
import { cleanupTestTempDir, createTestTempDir } from "../../shared/test-temp-dir";
import {
    indexMessagesAfterOrdinal,
    indexSingleMessage,
    markMessageIndexDirty,
    messageIndexSweptKey,
} from "./message-index";
import {
    __resetMessageIndexAsyncForTests,
    getMessageIndexQueueHeapStats,
    isMessageIndexSearchable,
    scheduleClearAndReindex,
    scheduleIncrementalIndex,
    scheduleReconciliation,
} from "./message-index-async";
import { searchMessageHistory } from "./search";

/*
 * Histories that change while the index is behind: an undo that nobody could record
 * yet, a copied or restarted host, and messages the host stores or finishes late.
 */

const SESSION = "ses-second-check";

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

const history = (count: number): RawMessage[] =>
    Array.from({ length: count }, (_, i) =>
        message(`m-${i + 1}`, i + 1, `firstword${i + 1} as written`),
    );

/** A host store whose messages the test changes. */
function hostOf(messages: RawMessage[]) {
    const host = {
        messages,
        getCount: () => host.messages.length,
        readPage: (_session: string, after: number, limit: number, through: number) =>
            host.messages.slice(after, Math.min(after + limit, through)),
    };
    return host;
}

let root: string;
let db: Database;
let other: Database;

function found(word: string): string[] {
    return searchMessageHistory(db, {
        sessionId: SESSION,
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

const turn = () => new Promise<void>((resolve) => setImmediate(resolve));

/** The event of a finished message, written by the live path. */
async function announce(entry: RawMessage): Promise<void> {
    scheduleIncrementalIndex(db, SESSION, entry.id, () => entry);
    while (
        getMessageIndexQueueHeapStats().incrementalTimers > 0 ||
        getMessageIndexQueueHeapStats().pendingIncremental > 0
    )
        await new Promise<void>((resolve) => setTimeout(resolve, 1));
}

/** Holds the work that waits for the two minutes after a start. */
function holdBootQuiet() {
    const queued: Array<() => void> = [];
    const mock = spyOn(bootQuiet, "scheduleAfterBootQuiet").mockImplementation((work) => {
        queued.push(work);
        return setTimeout(() => {}, 0);
    });
    return async () => {
        mock.mockRestore();
        for (const work of queued.splice(0)) work();
        for (let i = 0; i < 3; i++) await turn();
        await settled();
    };
}

/** Forget all that the process knows, as a crash does. */
const crash = () => __resetMessageIndexAsyncForTests();

/** Open the chat again, twice, so that nothing depends on a single run. */
async function openAgain(host: ReturnType<typeof hostOf>): Promise<void> {
    for (let i = 0; i < 2; i++) {
        crash();
        scheduleReconciliation(db, SESSION, host);
        await settled();
    }
}

beforeEach(async () => {
    bootQuiet.setBootQuietPeriodForTests(null);
    crash();
    root = createTestTempDir("index-second-check-").dir;
    db = await openTestDatabase(join(root, "context.db"));
    db.exec("UPDATE message_fts_rowid_map_backfill_state SET completed = 1");
    other = openTestDb(join(root, "context.db"));
});

afterEach(async () => {
    await settled();
    closeQuietly(other);
    closeQuietly(db);
    crash();
    cleanupTestTempDir(root);
});

describe("an undo that is recorded late", () => {
    it("removes every undone text when the next answer is indexed before the record", async () => {
        // OpenCode 2 announces answers only. Questions wait for the background run.
        const before = history(10);
        const host = hostOf(before);
        indexMessagesAfterOrdinal(db, SESSION, before, 0);
        const quietIsOver = holdBootQuiet();

        // The user takes back messages 9 and 10 while another process holds the writer.
        host.messages = before.slice(0, 8);
        other.exec("BEGIN IMMEDIATE");
        try {
            scheduleClearAndReindex(db, SESSION, host, "m-9");
            for (let i = 0; i < 5; i++) await turn();
            expect(isMessageIndexSearchable(SESSION)).toBe(false);
        } finally {
            other.exec("ROLLBACK");
        }

        // The next question and its answer follow before the two minutes are over.
        host.messages = [
            ...before.slice(0, 8),
            message("n-9", 9, "newquestion words"),
            message("n-10", 10, "newanswer words"),
        ];
        await announce(host.messages[9] as RawMessage);
        await quietIsOver();

        expect(isMessageIndexSearchable(SESSION)).toBe(true);
        expect(found("firstword10")).toEqual([]);
        expect(found("newanswer")).toEqual(["n-10"]);
        expect({ undone: found("firstword9"), next: found("newquestion") }).toEqual({
            undone: [],
            next: ["n-9"],
        });
    });

    it("is found after a crash when the chat goes on before the first index run", async () => {
        const before = history(10);
        indexMessagesAfterOrdinal(db, SESSION, before, 0);
        // The host removed 9 and 10 and stored the next question and its answer. Then the
        // process ended, before anything of this reached the index.
        crash();
        const quietIsOver = holdBootQuiet();
        const host = hostOf([
            ...before.slice(0, 8),
            message("n-9", 9, "newquestion words"),
            message("n-10", 10, "newanswer words"),
        ]);
        // The user goes on at once. The index of this chat ends at 10, so 11 fits behind it.
        scheduleReconciliation(db, SESSION, host);
        host.messages = [...host.messages, message("n-11", 11, "thirdquestion words")];
        await announce(host.messages[10] as RawMessage);
        await quietIsOver();
        await openAgain(host);

        expect(found("thirdquestion")).toEqual(["n-11"]);
        expect({ undone: found("firstword9"), next: found("newanswer") }).toEqual({
            undone: [],
            next: ["n-10"],
        });
    });
});

describe("a host that is not the only one, or not in order", () => {
    it("a copied store with a shorter history of the chat deletes nothing", async () => {
        // The copy has the first six messages. The chat went on in the first store.
        const whole = history(10);
        indexMessagesAfterOrdinal(db, SESSION, whole, 0);
        crash();
        scheduleReconciliation(db, SESSION, hostOf(whole.slice(0, 6)));
        await settled();
        expect(found("firstword9")).toEqual(["m-9"]);
    });

    it("a message that the host stores late replaces no other message", async () => {
        // OpenCode 1 orders by creation time. A message that is stored after younger ones
        // takes a position in the middle, and all behind it move by one.
        const before = history(10);
        const host = hostOf(before);
        indexMessagesAfterOrdinal(db, SESSION, before, 0);
        scheduleReconciliation(db, SESSION, host);
        await settled();
        const late = message("late", 9, "lateword words");
        host.messages = [
            ...before.slice(0, 8),
            late,
            ...before.slice(8).map((entry) => ({ ...entry, ordinal: entry.ordinal + 1 })),
        ];
        await announce(late);
        // The chat goes on, and is opened again later.
        host.messages = [...host.messages, message("n-12", 12, "nextanswer words")];
        await announce(host.messages[11] as RawMessage);
        scheduleReconciliation(db, SESSION, host);
        await settled();
        await openAgain(host);
        expect(found("lateword")).toEqual(["late"]);
        expect(found("nextanswer")).toEqual(["n-12"]);
        expect(found("firstword9")).toEqual(["m-9"]);
    });

    it("an answer that was indexed half written is completed after a restart", async () => {
        const before = history(9);
        const host = hostOf([...before, message("m-10", 10, "beginning of the answer")]);
        // The first index run comes in the middle of the answer. The process ends later,
        // without the event that finishes the message.
        scheduleReconciliation(db, SESSION, host);
        await settled();
        host.messages = [
            ...before,
            message("m-10", 10, "beginning of the answer and its conclusionword"),
        ];
        await openAgain(host);
        expect(found("beginning")).toEqual(["m-10"]);
        expect(found("conclusionword")).toEqual(["m-10"]);
    });
});

it("a repair that starts in front of unreachable positions keeps their messages", () => {
    // A Pi branch can lose its first messages; here 1 to 3 have no id any more.
    const before = history(10);
    indexMessagesAfterOrdinal(db, SESSION, before, 0);
    const cut = before.map((entry) =>
        entry.ordinal <= 3 ? { id: "", ordinal: entry.ordinal, role: "system", parts: [] } : entry,
    );
    markMessageIndexDirty(db, SESSION, 2);
    indexMessagesAfterOrdinal(db, SESSION, cut, 0, 10);
    // The search needs every word of a query, so the messages are asked for one by one.
    expect([1, 2, 3].flatMap((ordinal) => found(`firstword${ordinal}`))).toEqual([
        "m-1",
        "m-2",
        "m-3",
    ]);
});

it("the comparison of stored texts lets other work in after a bounded number of host reads", async () => {
    // A repair of an older version stored the new source of every message whose text it
    // reads differently, and kept the old search row.
    const count = 600;
    const before = history(count);
    const edited = before.map((entry) =>
        message(entry.id, entry.ordinal, `edited${entry.ordinal}`),
    );
    indexMessagesAfterOrdinal(db, SESSION, before, 0);
    for (const entry of edited) indexSingleMessage(db, SESSION, entry);
    db.prepare("UPDATE message_history_fts SET content = 'old words' WHERE session_id = ?").run(
        SESSION,
    );
    const host = hostOf(edited);
    const readPage = host.readPage;
    let reads = 0;
    let most = 0;
    host.readPage = (session, after, limit, through) => {
        if (reads++ === 0)
            setImmediate(() => {
                reads = 0;
            });
        most = Math.max(most, reads);
        return readPage(session, after, limit, through);
    };
    scheduleReconciliation(db, SESSION, host);
    await settled();
    expect(
        db
            .prepare("SELECT value FROM schema_migrations_meta WHERE key = ?")
            .get(messageIndexSweptKey(SESSION)),
    ).toEqual({ value: "done" });
    expect(found("old")).toEqual([]);
    expect(most).toBeLessThanOrEqual(100);
});
