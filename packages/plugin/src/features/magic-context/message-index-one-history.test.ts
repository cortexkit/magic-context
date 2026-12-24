/// <reference types="bun-types" />

import { afterEach, beforeEach, describe, expect, it, spyOn } from "bun:test";
import { join } from "node:path";
import {
    leadInFromIds,
    type RawMessage,
    readRawSessionMessageIdPageFromDb,
    readRawSessionMessageIdsBeforeFromDb,
    readRawSessionMessagePartsByIdFromDb,
    readRawSessionMessagesFromDb,
} from "../../hooks/magic-context/read-session-raw";
import { setBootQuietPeriodForTests } from "../../plugin/boot-quiet";
import type { Database } from "../../shared/sqlite";
import { openTestDatabase, openTestDb } from "../../shared/test-db";
import { cleanupTestTempDir, createTestTempDir } from "../../shared/test-temp-dir";
import { createV2RawMessageReader } from "../../v2/hooks/store";
import { V2StoreReader } from "../../v2/store-reader";
import {
    getDirtyIndexFloor,
    getUndoneIndexBoundary,
    indexMessagesAfterOrdinal,
    indexSingleMessage,
} from "./message-index";
import {
    __resetMessageIndexAsyncForTests,
    getMessageIndexQueueHeapStats,
    scheduleIncrementalIndex,
    scheduleReconciliation,
} from "./message-index-async";
import { sweepSearchTexts } from "./message-index-sweep";
import { findDivergence, findKeptOnBranch, markMessagesUndone } from "./message-index-undo";

/*
 * The index of a chat is a copy of one history, without a gap, from the first message
 * to its end. These tests hold the writers to it, and what is concluded from it.
 */

const SESSION = "ses-one-history";

let root: string;
let db: Database;

const message = (id: string, ordinal: number, text = `text of ${id}`): RawMessage => ({
    id,
    ordinal,
    role: ordinal % 2 === 1 ? "user" : "assistant",
    parts: [{ type: "text", text }],
    version: null,
    createdAt: 1_000 + ordinal,
});
const history = (count: number) =>
    Array.from({ length: count }, (_, i) => message(`m-${i + 1}`, i + 1));

/** The readers of a host whose messages are in one list. */
function hostOf(messages: RawMessage[]) {
    const readBefore = (_session: string, next: RawMessage, distance: number) =>
        leadInFromIds(
            next,
            distance,
            messages
                .slice(0, next.ordinal - 1)
                .reverse()
                .slice(0, distance)
                .map((entry) => entry.id),
            (id) => messages.find((entry) => entry.id === id) ?? null,
        );
    return {
        one: Object.assign(
            (_session: string, id: string) => messages.find((entry) => entry.id === id) ?? null,
            { readBefore },
        ),
        all: {
            getCount: () => messages.length,
            readPage: (_session: string, after: number, limit: number, through: number) =>
                messages.slice(after, Math.min(after + limit, through)),
            readBefore,
        },
    };
}

const indexedIds = () =>
    (
        db
            .prepare(
                "SELECT message_id AS id FROM message_history_source WHERE session_id = ? ORDER BY message_ordinal",
            )
            .all(SESSION) as Array<{ id: string }>
    ).map((row) => row.id);

async function settled(): Promise<void> {
    while (
        getMessageIndexQueueHeapStats().queueLength > 0 ||
        getMessageIndexQueueHeapStats().activeSessionLocks > 0
    )
        await new Promise<void>((resolve) => setTimeout(resolve, 1));
}

beforeEach(async () => {
    setBootQuietPeriodForTests(null);
    __resetMessageIndexAsyncForTests();
    root = createTestTempDir("index-one-history-").dir;
    db = await openTestDatabase(join(root, "context.db"));
    db.exec("UPDATE message_fts_rowid_map_backfill_state SET completed = 1");
});

afterEach(async () => {
    await settled();
    __resetMessageIndexAsyncForTests();
    db.close();
    cleanupTestTempDir(root);
});

describe("a live write", () => {
    it.each([
        ["the last indexed message", "m-2", true],
        ["another message", "x-2", false],
        ["an unknown one", undefined, false],
    ])("behind %s on the host", (_, previousId, appended) => {
        indexMessagesAfterOrdinal(db, SESSION, history(2), 0);
        const next = message("m-3", 3);
        indexSingleMessage(db, SESSION, next, undefined, undefined, undefined, previousId);
        expect(indexedIds()).toEqual(appended ? ["m-1", "m-2", "m-3"] : ["m-1", "m-2"]);
        // A refused message leaves the position where a run has to start.
        expect(getDirtyIndexFloor(db, SESSION)).toBe(appended ? null : 3);
    });

    it("replaces no other message at its position", () => {
        indexMessagesAfterOrdinal(db, SESSION, history(3), 0);
        expect(indexSingleMessage(db, SESSION, message("x-2", 2))).toBe(false);
        expect(indexedIds()).toEqual(["m-1", "m-2", "m-3"]);
        expect(getDirtyIndexFloor(db, SESSION)).toBe(2);
    });

    it.each([
        [20, true],
        [21, false],
    ])("takes %i missing messages in front along: %s", async (missing, taken) => {
        const messages = history(3 + missing + 1);
        indexMessagesAfterOrdinal(db, SESSION, messages.slice(0, 3), 0);
        scheduleIncrementalIndex(db, SESSION, `m-${messages.length}`, hostOf(messages).one);
        await settled();
        expect(indexedIds()).toHaveLength(taken ? messages.length : 3);
    });

    it("begins an empty index at the first message", async () => {
        scheduleIncrementalIndex(db, SESSION, "m-3", hostOf(history(3)).one);
        await settled();
        expect(indexedIds()).toEqual(["m-1", "m-2", "m-3"]);
    });

    it("asks for a run when it does not fit, and the run follows the host", async () => {
        const before = history(4);
        scheduleReconciliation(db, SESSION, hostOf(before).all);
        await settled();
        // The host lost 3 and 4 while nobody listened, and the chat goes on.
        const present = [...before.slice(0, 2), message("n-3", 3), message("n-4", 4)];
        const host = hostOf(present);
        __resetMessageIndexAsyncForTests();
        scheduleReconciliation(db, SESSION, hostOf(before.slice(0, 2)).all);
        await settled();
        // A shorter history is no evidence.
        expect(indexedIds()).toEqual(["m-1", "m-2", "m-3", "m-4"]);
        scheduleReconciliation(db, SESSION, host.all);
        await settled();
        present.push(message("n-5", 5));
        scheduleIncrementalIndex(db, SESSION, "n-5", host.one);
        await settled();
        expect(indexedIds()).toEqual(["m-1", "m-2", "n-3", "n-4", "n-5"]);
        expect(getDirtyIndexFloor(db, SESSION)).toBeNull();
    });
});

describe("the common part", () => {
    it("ends in front of another message, and nothing else proves an end", () => {
        indexMessagesAfterOrdinal(db, SESSION, history(100), 0);
        const differsFrom = (first: number) => (_id: string, ordinal: number) => ordinal < first;
        expect(findDivergence(db, SESSION, 100, differsFrom(61))).toBe(60);
        expect(findDivergence(db, SESSION, 100, differsFrom(1))).toBe(0);
        expect(findDivergence(db, SESSION, 40, differsFrom(61))).toBeUndefined();
        expect(findDivergence(db, SESSION, 100, () => undefined)).toBeUndefined();
    });

    it("is found by ids on a branch that begins later than the index", () => {
        indexMessagesAfterOrdinal(db, SESSION, history(10), 0);
        expect(findKeptOnBranch(db, SESSION, ["m-5", "m-6", "m-7", "x-8"])).toBe(7);
        expect(findKeptOnBranch(db, SESSION, ["x-1"])).toBe(0);
    });
});

describe("the one-time comparison", () => {
    it("records the first position where the host has another message", () => {
        // An older version put a message of an undone history back into the middle.
        const messages = history(250);
        const mixed = messages.map((entry) =>
            entry.ordinal === 130 ? message("undone", 130) : entry,
        );
        indexMessagesAfterOrdinal(db, SESSION, mixed, 0);
        const ids = messages.map((entry) => entry.id);
        const host = {
            readMessage: () => {
                throw new Error("no text differs, so no message may be read");
            },
            readIds: (after: number, limit: number) => ids.slice(after, after + limit),
        };
        let state = sweepSearchTexts(db, SESSION, host).state;
        for (; state === "more"; state = sweepSearchTexts(db, SESSION, host).state);
        expect(state).toBe("diverged");
        expect(getUndoneIndexBoundary(db, SESSION)).toBe(129);
        // An unfinished removal does not stop the comparison from ending the same way.
        markMessagesUndone(db, SESSION, 100);
        expect(sweepSearchTexts(db, SESSION, host).state).toBe("diverged");
        expect(getUndoneIndexBoundary(db, SESSION)).toBe(100);
    });

    it("ends a step when its time is over", () => {
        const messages = history(60);
        indexMessagesAfterOrdinal(db, SESSION, messages, 0);
        db.prepare("UPDATE message_history_fts SET content = 'outdated' WHERE session_id = ?").run(
            SESSION,
        );
        let now = 0;
        const clock = spyOn(performance, "now").mockImplementation(() => now);
        try {
            let reads = 0;
            const step = sweepSearchTexts(db, SESSION, {
                readMessage: (_id, ordinal) => {
                    reads++;
                    now += 10;
                    return messages[ordinal - 1];
                },
            });
            // The third read passes 25 ms.
            expect({ reads, ...step }).toEqual({ reads: 3, state: "more", repaired: 3 });
        } finally {
            clock.mockRestore();
        }
    });
});

describe("what a host has in front of a message", () => {
    it("OpenCode 1: the same as the whole history, also across finished summaries", () => {
        const raw = openTestDb(join(root, "opencode.db"));
        try {
            raw.exec(`CREATE TABLE message (id TEXT PRIMARY KEY, session_id TEXT, time_created INTEGER, time_updated INTEGER, data TEXT);
                CREATE TABLE part (id TEXT PRIMARY KEY, message_id TEXT, session_id TEXT, time_created INTEGER, time_updated INTEGER, data TEXT);`);
            for (let i = 1; i <= 30; i++) {
                // Summaries have no position. Two messages of one time are ordered by id.
                const summary = [6, 7, 8, 20].includes(i);
                raw.prepare("INSERT INTO message VALUES (?,?,?,?,?)").run(
                    `m${String(i).padStart(2, "0")}`,
                    SESSION,
                    Math.ceil(i / 2),
                    i,
                    JSON.stringify(
                        summary
                            ? { role: "assistant", summary: true, finish: "stop" }
                            : { role: "user" },
                    ),
                );
            }
            const all = readRawSessionMessagesFromDb(raw, SESSION);
            expect(all).toHaveLength(26);
            expect(readRawSessionMessageIdPageFromDb(raw, SESSION, 3, 9)).toEqual(
                all.slice(3, 12).map((entry) => entry.id),
            );
            for (const next of all)
                for (const distance of [1, 4, 26]) {
                    const start = next.ordinal - distance;
                    const ids = readRawSessionMessageIdsBeforeFromDb(
                        raw,
                        SESSION,
                        { id: next.id, timeCreated: next.createdAt as number },
                        distance,
                    );
                    const leadIn = leadInFromIds(next, distance, ids, (id) =>
                        readRawSessionMessagePartsByIdFromDb(raw, SESSION, id),
                    );
                    if (start < 0) expect(leadIn).toBeNull();
                    else
                        expect(leadIn).toEqual({
                            previousId: all[start - 1]?.id,
                            between: all.slice(start, next.ordinal - 1),
                        });
                }
        } finally {
            raw.close();
        }
    });

    it("OpenCode 2: the same as a page, without the rows that have no position", () => {
        const path = join(root, "opencode2.db");
        const raw = openTestDb(path);
        try {
            raw.exec(
                "CREATE TABLE session_message (id TEXT PRIMARY KEY, session_id TEXT, type TEXT, seq INTEGER, time_created INTEGER, data TEXT)",
            );
            for (let i = 1; i <= 12; i++)
                raw.prepare("INSERT INTO session_message VALUES (?,?,?,?,?,?)").run(
                    `m${i}`,
                    SESSION,
                    i % 5 === 0 ? "compaction" : "user",
                    i,
                    i,
                    JSON.stringify({ text: `text ${i}` }),
                );
            const reader = createV2RawMessageReader(() => new V2StoreReader(path), path);
            const all = reader.readPage(SESSION, 0, 100, 100);
            expect(all).toHaveLength(10);
            expect(reader.readIds(SESSION, 2, 5)).toEqual(all.slice(2, 7).map((entry) => entry.id));
            const last = all[9] as RawMessage;
            expect(reader.readBefore(SESSION, last, 4)).toEqual({
                previousId: all[5]?.id,
                between: all.slice(6, 9),
            });
            expect(reader.readBefore(SESSION, last, 10)).toEqual({
                previousId: undefined,
                between: all.slice(0, 9),
            });
            expect(reader.readBefore(SESSION, last, 11)).toBeNull();
        } finally {
            raw.close();
        }
    });
});
