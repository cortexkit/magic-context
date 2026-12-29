/// <reference types="bun-types" />

import { afterEach, beforeEach, describe, expect, it, spyOn } from "bun:test";
import { join } from "node:path";
import type { RawMessage } from "../../hooks/magic-context/read-session-raw";
import { setBootQuietPeriodForTests } from "../../plugin/boot-quiet";
import type { Database } from "../../shared/sqlite";
import { closeQuietly } from "../../shared/sqlite-helpers";
import { openTestDatabase, openTestDb } from "../../shared/test-db";
import { cleanupTestTempDir, createTestTempDir } from "../../shared/test-temp-dir";
import { backfillMessageFtsRowidMapBatch } from "./message-fts-rowid-map";
import {
    getDirtyIndexFloor,
    getLastIndexedOrdinal,
    indexMessagesAfterOrdinal,
    indexSingleMessage,
    markMessageIndexDirty,
    messageIndexSweptKey,
    readIndexFloor,
} from "./message-index";
import {
    __resetMessageIndexAsyncForTests,
    clearSessionTracking,
    getMessageIndexQueueHeapStats,
    isSessionReconciled,
    type MessageReconciliationSource,
    scheduleIncrementalIndex,
    scheduleReconciliation,
} from "./message-index-async";
import { markMessagesUndone, removeUndoneRows } from "./message-index-undo";
import { searchMessageHistory } from "./search";
import { deleteSessionScopedRows } from "./storage-session-tables";

/*
 * Rules of the message index that only show when something else happens at the same
 * time: a host that can't be read, a second process, a clock that stands still.
 */

const SESSION = "ses-rules";
const MESSAGES = 230;

let root: string;
let db: Database;
let other: Database;

const oldText = (ordinal: number) => `secretword${ordinal} as first written`;

function message(ordinal: number, text = oldText(ordinal), version = 1): RawMessage {
    return {
        id: `m-${ordinal}`,
        ordinal,
        role: ordinal % 2 === 1 ? "user" : "assistant",
        parts: [{ type: "text", text }],
        version,
        createdAt: 1_000 + ordinal,
    };
}

const edited = (ordinal: number) => message(ordinal, `edited ${ordinal}`, 2);
const history = (count = MESSAGES) => Array.from({ length: count }, (_, i) => message(i + 1));
const historyWith = (edits: number[], count = MESSAGES) =>
    history(count).map((entry) => (edits.includes(entry.ordinal) ? edited(entry.ordinal) : entry));

function hostOf(messages: RawMessage[]) {
    return {
        getCount: () => messages.length,
        readPage: (_session: string, after: number, limit: number, through: number) =>
            messages.slice(after, Math.min(after + limit, through)),
    };
}

function found(word: string, dateRange: { from: number; to: number } | null = null): string[] {
    return searchMessageHistory(db, {
        sessionId: SESSION,
        query: word,
        probes: [],
        limit: 50,
        collectDiagnostics: false,
        dateRange,
    }).results.map((hit) => hit.messageId);
}

async function settled(): Promise<void> {
    while (
        getMessageIndexQueueHeapStats().queueLength > 0 ||
        getMessageIndexQueueHeapStats().activeSessionLocks > 0
    )
        await new Promise<void>((resolve) => setTimeout(resolve, 1));
}

async function touch(source: MessageReconciliationSource): Promise<void> {
    scheduleReconciliation(db, SESSION, source);
    await settled();
}

/** Forget all that the process knows, as a crash does, and open the chat again. */
async function restart(source: MessageReconciliationSource): Promise<void> {
    __resetMessageIndexAsyncForTests();
    await touch(source);
}

/** Leave the old text in the search row of a message whose source is recorded as edited. */
function outdate(ordinal: number): void {
    indexSingleMessage(db, SESSION, edited(ordinal));
    db.prepare(
        "UPDATE message_history_fts SET content = ? WHERE session_id = ? AND message_id = ?",
    ).run(oldText(ordinal), SESSION, `m-${ordinal}`);
}

/** Messages indexed before v0.33 have no row that tells their position by their id. */
const forgetSources = (through: number) =>
    db
        .prepare("DELETE FROM message_history_source WHERE session_id = ? AND message_ordinal <= ?")
        .run(SESSION, through);

const comparisonKey = () =>
    db
        .prepare("SELECT value FROM schema_migrations_meta WHERE key = ?")
        .get(messageIndexSweptKey(SESSION)) as { value: string } | null | undefined;

/** Stop the clock behind every time that is stored already. */
function stopClock(): () => void {
    const now = Date.now() + 1_000_000;
    const clock = spyOn(Date, "now").mockReturnValue(now);
    return () => clock.mockRestore();
}

beforeEach(async () => {
    setBootQuietPeriodForTests(null);
    __resetMessageIndexAsyncForTests();
    root = createTestTempDir("index-rules-").dir;
    db = await openTestDatabase(join(root, "context.db"));
    db.exec("UPDATE message_fts_rowid_map_backfill_state SET completed = 1");
    indexMessagesAfterOrdinal(db, SESSION, history(), 0);
    other = openTestDb(join(root, "context.db"));
});

afterEach(() => {
    clearSessionTracking(SESSION);
    __resetMessageIndexAsyncForTests();
    closeQuietly(other);
    closeQuietly(db);
    cleanupTestTempDir(root);
});

describe("the one-time comparison of stored texts", () => {
    it("stops when only an older view of the branch is left, and takes no message for deleted", async () => {
        outdate(205);
        const whole = historyWith([205]);
        let switched = false;
        const source = {
            getCount: () => (switched ? 100 : whole.length),
            readPage: (_session: string, after: number, limit: number, through: number) =>
                whole
                    .slice(0, switched ? 100 : undefined)
                    .slice(after, Math.min(after + limit, through)),
            // The user switches the session after the index run, before the comparison
            // reads its first message. The view that is left ends at message 100.
            hasCurrentView: () => {
                switched ||= isSessionReconciled(SESSION);
                return !switched;
            },
        };
        await touch(source);
        expect(switched).toBe(true);
        expect(found("secretword205")).toEqual(["m-205"]);
        expect(comparisonKey()).toBeFalsy();

        // Back in the session the comparison goes on and reads the present text.
        clearSessionTracking(SESSION);
        await touch(hostOf(whole));
        expect(found("secretword205")).toEqual([]);
        expect(found("edited")).toEqual(["m-205"]);
    });

    it("does not start for a host whose history is shorter than the index", async () => {
        outdate(205);
        // An older copy of the store has only the beginning of the chat.
        await touch(hostOf(history(3)));
        expect(isSessionReconciled(SESSION)).toBe(true);
        expect(comparisonKey()).toBeFalsy();
        expect(found("secretword205")).toEqual(["m-205"]);
    });

    it("leaves no key behind when the chat is deleted", async () => {
        await touch(hostOf(history()));
        expect(comparisonKey()).toEqual({ value: "done" });
        db.transaction(() => deleteSessionScopedRows(db, [SESSION])).immediate();
        expect(comparisonKey()).toBeFalsy();
    });
});

describe("recovering cancelled index writes", () => {
    it("rewinds an unknown legacy edit when the host cannot supply prefix IDs", async () => {
        forgetSources(5);
        scheduleIncrementalIndex(db, SESSION, "m-5", () => null);
        clearSessionTracking(SESSION);
        const host = hostOf(historyWith([5]));
        const readIds = spyOn({ readIds: () => undefined }, "readIds");

        await touch({ ...host, readIds });

        expect(readIds).toHaveBeenCalledWith(SESSION, 0, MESSAGES);
        expect(found("secretword5")).toEqual([]);
        expect(found("edited")).toEqual(["m-5"]);
    });

    it("replays a known position earlier than the position recorded for the same ID", async () => {
        // The cancelled write's view put the ID at five; the index associates it with 20.
        scheduleIncrementalIndex(db, SESSION, "m-20", { ...edited(5), id: "m-20" });
        clearSessionTracking(SESSION);

        await touch(hostOf(historyWith([5])));

        expect(found("secretword5")).toEqual([]);
        expect(found("edited")).toEqual(["m-5"]);
    });

    it("does not enumerate prefix IDs for a detached write when nothing is indexed", async () => {
        const emptySession = "ses-no-indexed-prefix";
        scheduleIncrementalIndex(db, emptySession, "m-1", () => null);
        clearSessionTracking(emptySession);
        const host = hostOf([]);
        const readIds = spyOn({ readIds: () => [] }, "readIds");

        scheduleReconciliation(db, emptySession, { ...host, readIds });
        await settled();

        expect(isSessionReconciled(emptySession)).toBe(true);
        expect(getLastIndexedOrdinal(db, emptySession)).toBe(0);
        expect(readIds).not.toHaveBeenCalled();
    });

    it("keeps the earliest known position across two cancelled writes of one ID", async () => {
        forgetSources(5);
        scheduleIncrementalIndex(db, SESSION, "m-5", edited(5));
        clearSessionTracking(SESSION);
        scheduleIncrementalIndex(db, SESSION, "m-5", { ...edited(20), id: "m-5" });
        clearSessionTracking(SESSION);

        await touch(hostOf(historyWith([5])));

        expect(found("secretword5")).toEqual([]);
        expect(found("edited")).toEqual(["m-5"]);
    });

    it("recovers a failed live reader that has no scheduled retry when the chat closes", async () => {
        let attempts = 0;
        scheduleIncrementalIndex(db, SESSION, "m-5", () => {
            attempts++;
            throw new Error("host could not decode the live update");
        });
        await settled();
        expect(attempts).toBe(1);
        expect(getDirtyIndexFloor(db, SESSION)).toBeNull();
        expect(found("secretword5")).toEqual(["m-5"]);
        clearSessionTracking(SESSION);

        await touch(hostOf(historyWith([5])));

        expect(attempts).toBe(1);
        expect(found("secretword5")).toEqual([]);
        expect(found("edited")).toEqual(["m-5"]);
    });
});

describe("a live write that has to wait", () => {
    it("is repeated with the source of the newest event", async () => {
        let announced = false;
        scheduleIncrementalIndex(db, SESSION, "m-5", () => {
            if (!announced) {
                announced = true;
                // The first event's text is read. The second event brings its own.
                queueMicrotask(() =>
                    scheduleIncrementalIndex(db, SESSION, "m-5", message(5, "secondedit words", 3)),
                );
            }
            return message(5, "firstedit words", 2);
        });
        await settled();
        expect(announced).toBe(true);
        expect(found("firstedit")).toEqual([]);
        expect(found("secondedit")).toEqual(["m-5"]);
    });

    it("stays remembered when the host cannot tell its position", async () => {
        forgetSources(200);
        let retiredReads = 0;
        scheduleIncrementalIndex(db, SESSION, "m-5", () => {
            retiredReads++;
            return edited(5);
        });
        // Leaving the chat drops the write before it runs.
        clearSessionTracking(SESSION);
        let readable = false;
        const host = { ...hostOf(historyWith([5])), hasCurrentView: () => readable };
        await touch(host);
        expect(found("secretword5")).toEqual(["m-5"]);

        readable = true;
        clearSessionTracking(SESSION);
        await touch(host);
        expect(found("secretword5")).toEqual([]);
        expect(found("edited")).toEqual(["m-5"]);
        expect(retiredReads).toBe(0);
    });

    it("does not ask a host for the position while the host is not ready", async () => {
        forgetSources(200);
        let reads = 0;
        const read = () => {
            reads++;
            return edited(5);
        };
        scheduleIncrementalIndex(
            db,
            SESSION,
            "m-5",
            Object.assign(read, { prepare: async () => false }),
        );
        await settled();
        expect(reads).toBe(0);
        // The message is not forgotten: the next index run asks for it.
        await touch(hostOf(historyWith([5])));
        expect(reads).toBeGreaterThan(0);
        expect(found("edited")).toEqual(["m-5"]);
    });

    it("is repaired by the next touch of a finished chat once its position is stored", async () => {
        await touch(hostOf(history()));
        expect(isSessionReconciled(SESSION)).toBe(true);
        scheduleIncrementalIndex(
            db,
            SESSION,
            "m-5",
            Object.assign(() => edited(5), { prepare: async () => false }),
        );
        await settled();
        expect(getDirtyIndexFloor(db, SESSION)).toBe(5);
        // The next attempt of the write itself is a minute away.
        await touch(hostOf(historyWith([5])));
        expect(found("secretword5")).toEqual([]);
        expect(found("edited")).toEqual(["m-5"]);
    });
});

describe("the time of the last change to a chat's progress", () => {
    it("grows with every change while the clock stands still", () => {
        const start = stopClock();
        try {
            const times = [
                () => markMessageIndexDirty(db, SESSION, 50),
                () => indexSingleMessage(db, SESSION, edited(50)),
                () => indexMessagesAfterOrdinal(db, SESSION, historyWith([50]), 50, MESSAGES),
                () => markMessagesUndone(db, SESSION, 200),
            ].map((change) => {
                change();
                return readIndexFloor(db, SESSION).changedAt;
            });
            for (const [index, time] of times.slice(1).entries())
                expect(time, `change ${index + 2}`).toBeGreaterThan(times[index] as number);
        } finally {
            start();
        }
    });

    /**
     * A host that hands out a page of `before`. Right after that another process does
     * its work, and from then on the host has `after`.
     */
    function overtakenHost(before: RawMessage[], after: RawMessage[], work: () => void) {
        let overtaken = false;
        return {
            overtaken: () => overtaken,
            getCount: () => (overtaken ? after : before).length,
            readPage: (session: string, from: number, limit: number, through: number) => {
                const page = hostOf(overtaken ? after : before).readPage(
                    session,
                    from,
                    limit,
                    through,
                );
                // Single messages are read to compare the end of the index.
                if (limit > 1 && !overtaken) {
                    overtaken = true;
                    work();
                }
                return page;
            },
        };
    }

    it("shows a page that an edit in the same millisecond has overtaken", async () => {
        const start = stopClock();
        try {
            markMessageIndexDirty(db, SESSION, 5);
            // The edit leaves the repair position at 5, so only the time tells.
            const host = overtakenHost(history(), historyWith([50]), () => {
                expect(indexSingleMessage(other, SESSION, edited(50))).toBe(true);
                expect(getDirtyIndexFloor(other, SESSION)).toBe(5);
            });
            await touch(host);
            expect(host.overtaken()).toBe(true);
        } finally {
            start();
        }
        expect(found("secretword50")).toEqual([]);
        expect(found("edited")).toEqual(["m-50"]);
        expect(getDirtyIndexFloor(db, SESSION)).toBeNull();
    });

    it("shows a page that an undo in the same millisecond has overtaken", async () => {
        const start = stopClock();
        try {
            markMessageIndexDirty(db, SESSION, 150);
            // The undo is over before the page is written, and leaves the position at 150.
            const host = overtakenHost(history(), history(200), () => {
                markMessagesUndone(other, SESSION, 200);
                while (!removeUndoneRows(other, SESSION).done);
                expect(getDirtyIndexFloor(other, SESSION)).toBe(150);
            });
            await touch(host);
            expect(host.overtaken()).toBe(true);
        } finally {
            start();
        }
        expect(found("secretword210")).toEqual([]);
        expect(found("secretword150")).toEqual(["m-150"]);
    });

    it("keeps a mark that another process sets between the read and the own mark", async () => {
        const now = Date.now() + 1_000_000;
        let raced = false;
        // The clock is asked exactly between the two.
        const clock = spyOn(Date, "now").mockImplementation(() => {
            if (!raced) {
                raced = true;
                // The other process stops before it writes its edit of message 120.
                markMessageIndexDirty(other, SESSION, 120);
            }
            return now;
        });
        try {
            expect(indexSingleMessage(db, SESSION, edited(50))).toBe(true);
        } finally {
            clock.mockRestore();
        }
        expect(raced).toBe(true);
        expect(getDirtyIndexFloor(db, SESSION)).toBe(50);
        await restart(hostOf(historyWith([50, 120])));
        expect(found("secretword120")).toEqual([]);
    });
});

it("a message with two rows is found by date in every step of filling the rowid map", () => {
    // The second row is newer and mapped already. The backfill meets the first row
    // before it, and may stop between the two.
    const second = db
        .prepare(
            `INSERT INTO message_history_fts (session_id, message_ordinal, message_id, role, content)
             VALUES (?, 205, 'm-205', 'user', 'newestword')`,
        )
        .run(SESSION) as { lastInsertRowid: number | bigint };
    db.prepare("DELETE FROM message_fts_rowid_map").run();
    db.prepare("INSERT INTO message_fts_rowid_map VALUES (?, 205, ?, 1205)").run(
        SESSION,
        second.lastInsertRowid,
    );
    db.exec("UPDATE message_fts_rowid_map_backfill_state SET completed = 0, watermark_rowid = 0");
    const range = { from: 1_000, to: 2_000 };
    expect(found("newestword", range)).toEqual(["m-205"]);
    backfillMessageFtsRowidMapBatch(db, 100);
    backfillMessageFtsRowidMapBatch(db, 100);
    for (let completed = false; !completed; ) {
        const step = backfillMessageFtsRowidMapBatch(db, 1);
        completed = step.completed;
        expect(found("newestword", range), `after row ${step.watermarkRowid}`).toEqual(["m-205"]);
    }
    expect(found("secretword205")).toEqual([]);
});
