/// <reference types="bun-types" />

import { afterEach, beforeEach, describe, expect, it, spyOn } from "bun:test";
import { join } from "node:path";
import { leadInFromIds, type RawMessage } from "../../hooks/magic-context/read-session-raw";
import * as bootQuiet from "../../plugin/boot-quiet";
import type { Database } from "../../shared/sqlite";
import { openTestDatabase, openTestDb } from "../../shared/test-db";
import { cleanupTestTempDir, createTestTempDir } from "../../shared/test-temp-dir";
import { createV2RawMessageReader } from "../../v2/hooks/store";
import { V2StoreReader } from "../../v2/store-reader";
import {
    getDirtyIndexFloor,
    getLastIndexedOrdinal,
    getUndoneIndexBoundary,
    indexMessagesAfterOrdinal,
    MessageIndexDiverged,
    markMessageIndexDirty,
    messageIndexSweptKey,
} from "./message-index";
import {
    __resetMessageIndexAsyncForTests,
    clearSessionTracking,
    getMessageIndexQueueHeapStats,
    type MessageReconciliationSource,
    scheduleClearAndReindex,
    scheduleIncrementalIndex,
    scheduleReconciliation,
} from "./message-index-async";
import { createMessageIndexReconciler } from "./message-index-reconcile-client";
import { markMessagesUndone } from "./message-index-undo";
import { searchMessageHistory } from "./search";

/*
 * No request to index may get lost. Nothing touches these chats again after the last
 * event, so whatever is missing then stays missing. Timers and the quiet period after a
 * start are held and released by the tests.
 */

const SESSION = "ses-runs";
type Reconciler = ReturnType<typeof createMessageIndexReconciler>;

let root: string;
let db: Database;
let other: Database;

const message = (id: string, ordinal: number, text = `text of ${id}`): RawMessage => ({
    id,
    ordinal,
    role: ordinal % 2 === 1 ? "user" : "assistant",
    parts: [{ type: "text", text }],
    version: null,
    createdAt: ordinal,
});
const history = (count: number, from = 1, name = "m") =>
    Array.from({ length: count }, (_, i) => message(`${name}-${from + i}`, from + i));

/** A host whose messages the test replaces, with the readers of OpenCode 1. */
function hostOf(messages: RawMessage[]) {
    const host = {
        messages,
        runs: 0,
        getCount: () => {
            host.runs++;
            return host.messages.length;
        },
        readPage: (_session: string, after: number, limit: number, through: number) =>
            host.messages.slice(after, Math.min(after + limit, through)),
        readIds: (_session: string, after: number, limit: number) =>
            host.messages.slice(after, after + limit).map((entry) => entry.id),
        readBefore: (_session: string, next: RawMessage, distance: number) =>
            leadInFromIds(
                next,
                distance,
                host.messages
                    .slice(0, next.ordinal - 1)
                    .reverse()
                    .slice(0, distance)
                    .map((entry) => entry.id),
                (id) => host.messages.find((entry) => entry.id === id) ?? null,
            ),
    };
    return host;
}

const liveSource = (host: ReturnType<typeof hostOf>) =>
    Object.assign(
        (_session: string, id: string) => host.messages.find((entry) => entry.id === id) ?? null,
        { readBefore: host.readBefore },
    );

/** An OpenCode 2 store file. A row's sequence number never comes back. */
function hostFile() {
    const path = join(root, "opencode2.db");
    const raw = openTestDb(path);
    raw.exec(`PRAGMA journal_mode=WAL; CREATE TABLE session_message (
        id TEXT PRIMARY KEY, session_id TEXT, type TEXT, seq INTEGER, time_created INTEGER, data TEXT);
        CREATE INDEX session_message_seq ON session_message(session_id,seq);`);
    let seq = 0;
    return {
        reader: createV2RawMessageReader(() => new V2StoreReader(path), path),
        append(...ids: string[]) {
            for (const id of ids) {
                const role = seq++ % 2 === 0 ? "user" : "assistant";
                const part = { type: "text", text: `text of ${id}` };
                raw.prepare("INSERT INTO session_message VALUES (?,?,?,?,?,?)").run(
                    id,
                    SESSION,
                    role,
                    seq,
                    seq,
                    JSON.stringify(role === "user" ? part : { content: [part] }),
                );
            }
        },
        remove: (from: number) =>
            raw.prepare("DELETE FROM session_message WHERE seq >= ?").run(from),
        ids: () =>
            (
                raw.prepare("SELECT id FROM session_message ORDER BY seq").all() as Array<{
                    id: string;
                }>
            ).map((row) => row.id),
        close: () => raw.close(),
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
/** Mark all rows as they are now. A row that is deleted and written again loses the mark. */
const stampRows = () => db.exec("UPDATE message_history_source SET harness = 'stamped'");
const countStamped = () =>
    (
        db
            .prepare("SELECT count(*) AS n FROM message_history_source WHERE harness = 'stamped'")
            .get() as { n: number }
    ).n;
const isFound = (id: string) =>
    searchMessageHistory(db, {
        sessionId: SESSION,
        query: `text of ${id}`,
        probes: [],
        limit: 50,
        collectDiagnostics: false,
        dateRange: null,
    }).results.some((hit) => hit.messageId === id);

async function idle(isBusy: () => boolean): Promise<void> {
    while (isBusy()) await new Promise<void>((resolve) => setImmediate(resolve));
}
const settled = () =>
    idle(() => {
        const stats = getMessageIndexQueueHeapStats();
        return stats.queueLength > 0 || stats.activeSessionLocks > 0;
    });
/** Live writes and undos are over. Runs may still wait for the quiet period. */
const writesSettled = () =>
    idle(() => {
        const stats = getMessageIndexQueueHeapStats();
        return stats.incrementalTimers + stats.pendingIncremental + stats.activeSessionLocks > 0;
    });

/** Hold the timers of one delay. The others run as usual. */
function holdTimers(delay: number) {
    const held: Array<() => void> = [];
    const timers: ReturnType<typeof setTimeout>[] = [];
    const schedule = setTimeout;
    const mock = spyOn(globalThis, "setTimeout").mockImplementation(((
        work: () => void,
        ms?: number,
    ) => {
        if (ms !== delay) return schedule(work, ms);
        const timer = schedule(() => {}, 0);
        held.push(work);
        timers.push(timer);
        return timer;
    }) as typeof setTimeout);
    return {
        held,
        timers,
        async fire() {
            for (const work of held.splice(0)) work();
            await settled();
        },
        restore: () => mock.mockRestore(),
    };
}

/** The process has just started: background runs wait until the test releases them. */
function holdQuietPeriod() {
    const queued: Array<() => void> = [];
    const mock = spyOn(bootQuiet, "scheduleAfterBootQuiet").mockImplementation((work) => {
        queued.push(work);
        return setTimeout(() => {}, 0);
    });
    return { queued, restore: () => mock.mockRestore() };
}

beforeEach(async () => {
    bootQuiet.setBootQuietPeriodForTests(null);
    __resetMessageIndexAsyncForTests();
    root = createTestTempDir("index-runs-").dir;
    db = await openTestDatabase(join(root, "context.db"));
    db.exec("UPDATE message_fts_rowid_map_backfill_state SET completed = 1");
    other = openTestDb(join(root, "context.db"));
});

describe("cancelled reconciliation work", () => {
    it("does not prepare a stale host view again after leaving during its retry yield", async () => {
        const closed = Promise.withResolvers<void>();
        const host = hostOf(history(4));
        const read = host.readPage;
        let prepares = 0;
        let conflicted = false;
        scheduleReconciliation(db, SESSION, {
            ...host,
            async prepare() {
                prepares++;
                return true;
            },
            readPage(...args) {
                const page = read(...args);
                if (!conflicted && args[2] > 1) {
                    conflicted = true;
                    markMessageIndexDirty(other, SESSION, 1);
                }
                return page;
            },
            discardReadView() {
                // Queue leaving before the stale run queues its yield continuation.
                setImmediate(() => {
                    clearSessionTracking(SESSION);
                    closed.resolve();
                });
            },
        });

        await closed.promise;
        await new Promise((resolve) => setImmediate(resolve));

        expect(prepares).toBe(1);
        expect(getLastIndexedOrdinal(db, SESSION)).toBe(0);
    });

    it("does not let a closed chat's deferred start consume the reopened chat's reader", async () => {
        const quiet = holdQuietPeriod();
        try {
            const old = hostOf(history(2));
            const reopened = hostOf(history(3));
            scheduleReconciliation(db, SESSION, old);
            clearSessionTracking(SESSION);
            scheduleReconciliation(db, SESSION, reopened);
            expect(quiet.queued).toHaveLength(2);

            for (const work of quiet.queued.splice(0)) work();
            await new Promise((resolve) => setImmediate(resolve));
            await new Promise((resolve) => setImmediate(resolve));

            expect(old.runs).toBe(0);
            expect(reopened.runs).toBeGreaterThan(0);
            expect(indexedIds()).toEqual(["m-1", "m-2", "m-3"]);
        } finally {
            quiet.restore();
        }
    });

    it.each([
        "leaving a queued undo",
        "replacing queued reconciliation with an undo",
    ])("releases the old host reader after %s", async (action) => {
        const quiet = holdQuietPeriod();
        function queueAndCancel() {
            const rows = history(2);
            const reader = () => rows;
            const old = new WeakRef(reader);
            if (action === "leaving a queued undo") {
                scheduleClearAndReindex(db, SESSION, reader, "m-2");
                clearSessionTracking(SESSION);
            } else {
                scheduleReconciliation(db, SESSION, reader);
                scheduleClearAndReindex(db, SESSION, hostOf(history(1)), "m-2");
            }
            return old;
        }
        try {
            indexMessagesAfterOrdinal(db, SESSION, history(2), 0);
            const old = queueAndCancel();
            expect(quiet.queued).toHaveLength(action === "leaving a queued undo" ? 1 : 2);
            // The held callback is still reachable, but should no longer own the reader.
            for (let turn = 0; turn < 5; turn++) {
                await new Promise((resolve) => setImmediate(resolve));
                Bun.gc(true);
            }
            expect(old.deref()).toBeUndefined();
        } finally {
            quiet.restore();
        }
    });
});

describe("delayed retries of live writes", () => {
    const notReady = () => Object.assign(() => null, { prepare: async () => false });

    it("cancels the earlier retry timer when a new message event arrives", async () => {
        const retry = holdTimers(60_000);
        const cancel = spyOn(globalThis, "clearTimeout");
        try {
            scheduleIncrementalIndex(db, SESSION, "m-1", notReady());
            await writesSettled();
            const timer = retry.timers[0];
            if (!timer) throw new Error("the first read did not schedule its retry");
            expect(cancel).not.toHaveBeenCalledWith(timer);

            scheduleIncrementalIndex(db, SESSION, "m-1", message("m-1", 1));

            expect(cancel).toHaveBeenCalledWith(timer);
            await writesSettled();
            expect(indexedIds()).toEqual(["m-1"]);
        } finally {
            clearSessionTracking(SESSION);
            cancel.mockRestore();
            retry.restore();
        }
    });

    it("ignores a delivered stale retry callback while a replacement retry is queued", async () => {
        const retry = holdTimers(60_000);
        try {
            scheduleIncrementalIndex(db, SESSION, "m-1", notReady());
            await writesSettled();
            scheduleIncrementalIndex(db, SESSION, "m-1", notReady());
            await writesSettled();
            expect(retry.held).toHaveLength(2);
            const stale = retry.held.shift();
            if (!stale) throw new Error("no earlier retry callback was delivered");

            stale();

            expect(getMessageIndexQueueHeapStats().incrementalTimers).toBe(0);
            await retry.fire();
            expect(retry.held).toHaveLength(1);
        } finally {
            clearSessionTracking(SESSION);
            retry.restore();
        }
    });
});

afterEach(async () => {
    __resetMessageIndexAsyncForTests();
    other.close();
    db.close();
    cleanupTestTempDir(root);
});

describe("a message that follows an undo in the quiet period after a start", () => {
    /** A chat of four messages whose last two are undone, and that goes on at once. */
    async function undoAndGoOn(undo: (host: ReturnType<typeof hostOf>) => Promise<void> | void) {
        const host = hostOf(history(4));
        indexMessagesAfterOrdinal(db, SESSION, host.messages, 0);
        const quiet = holdQuietPeriod();
        try {
            scheduleReconciliation(db, SESSION, host);
            host.messages = host.messages.slice(0, 2);
            await undo(host);
            host.messages = [...host.messages, message("n-3", 3), message("n-4", 4)];
            // OpenCode 2 announces the answer only.
            scheduleIncrementalIndex(db, SESSION, "n-4", liveSource(host));
            await writesSettled();
            // Nothing but the runs waited.
            expect(quiet.queued.length).toBeGreaterThan(0);
            expect(host.runs).toBe(0);
            expect([isFound("n-3"), isFound("n-4"), isFound("m-3")]).toEqual([true, true, false]);
            expect(indexedIds()).toEqual(["m-1", "m-2", "n-3", "n-4"]);
        } finally {
            quiet.restore();
        }
    }

    it("is found at once", () =>
        undoAndGoOn((host) => scheduleClearAndReindex(db, SESSION, host, "m-3")));

    it("is found when an edit in front of the undo was dropped by it", () =>
        undoAndGoOn((host) => {
            // An undo stops the writes that wait. Their messages are left to the next run.
            const edited = { ...message("m-1", 1, "edited words"), version: 2 };
            host.messages = [edited, ...host.messages.slice(1)];
            scheduleIncrementalIndex(db, SESSION, "m-1", liveSource(host));
            scheduleClearAndReindex(db, SESSION, host, "m-3");
        }).then(() => expect(getDirtyIndexFloor(db, SESSION)).toBe(1)));

    it("is found when an earlier process left the undo unfinished", () =>
        undoAndGoOn(() => markMessagesUndone(db, SESSION, 2)));

    it("is found when the store was busy at the undo", async () => {
        const second = holdTimers(1000);
        try {
            await undoAndGoOn(async (host) => {
                other.exec("BEGIN IMMEDIATE");
                try {
                    scheduleClearAndReindex(db, SESSION, host, "m-3");
                    await idle(() => second.held.length === 0);
                } finally {
                    other.exec("ROLLBACK");
                }
                expect(getUndoneIndexBoundary(db, SESSION)).toBeNull();
            });
        } finally {
            second.restore();
        }
    });

    it("is found with a real OpenCode 2 store and the worker", async () => {
        const file = hostFile();
        const worker = createMessageIndexReconciler(db, () => false);
        const source = { ...file.reader, reconciliationWorker: worker };
        const live = Object.assign(file.reader.findById, { readBefore: file.reader.readBefore });
        const quiet = holdQuietPeriod();
        try {
            file.append("m-1", "m-2");
            scheduleReconciliation(db, SESSION, source);
            scheduleIncrementalIndex(db, SESSION, "m-2", live);
            await writesSettled();
            file.append("m-3", "m-4");
            scheduleIncrementalIndex(db, SESSION, "m-4", live);
            await writesSettled();
            expect(indexedIds()).toEqual(["m-1", "m-2", "m-3", "m-4"]);

            file.remove(3);
            scheduleClearAndReindex(db, SESSION, source, "m-3");
            file.append("n-3", "n-4");
            scheduleIncrementalIndex(db, SESSION, "n-4", live);
            await writesSettled();
            expect([isFound("n-3"), isFound("n-4"), isFound("m-3")]).toEqual([true, true, false]);
        } finally {
            quiet.restore();
            await worker.stop();
            file.close();
        }
    });
});

describe("a run that ends before the host's end", () => {
    /** A worker that answers a page as the test says, and does nothing else. */
    const workerAnswering = (page: Reconciler["page"]) =>
        ({
            disposed: false,
            begin() {},
            cancel() {},
            logFallback() {},
            hold: () => async () => {},
            retire: async () => {},
            sweep: async () => ({ kind: "cancelled" as const }),
            removeUndone: async () => ({ kind: "unavailable" as const }),
            page,
        }) as unknown as Reconciler;

    /** The ways to end early. Each breaks while `broken()` says so. */
    const ways: Array<
        [string, (host: ReturnType<typeof hostOf>, broken: () => boolean) => object]
    > = [
        [
            "because a page has no message",
            (host, broken) => ({
                readPage: (...args: Parameters<typeof host.readPage>) =>
                    broken() && args[1] === 2 ? [] : host.readPage(...args),
            }),
        ],
        [
            "because the host cannot be read",
            (host, broken) => ({
                readPage: (...args: Parameters<typeof host.readPage>) => {
                    if (broken() && args[1] === 2) throw new Error("the host cannot be read");
                    return host.readPage(...args);
                },
            }),
        ],
        [
            "because the worker gave a page up",
            (_host, broken) => ({
                storePath: "host.db",
                reconciliationWorker: workerAnswering(async () => ({
                    kind: broken() ? "cancelled" : "unavailable",
                })),
            }),
        ],
        [
            "because a difference is not confirmed",
            (_host, broken) => ({
                storePath: "host.db",
                reconciliationWorker: workerAnswering(async () =>
                    broken() ? { kind: "diverged", ordinal: 99 } : { kind: "unavailable" },
                ),
                hasCurrentView: () => !broken(),
            }),
        ],
        [
            "because other processes keep marking failed writes",
            (host, broken) => ({
                readPage: (...args: Parameters<typeof host.readPage>) => {
                    if (broken() && args[2] > 1) markMessageIndexDirty(other, SESSION, 2);
                    return host.readPage(...args);
                },
            }),
        ],
    ];

    /** A run can prepare the host again before it gives up. Only firing the timer starts a new run. */
    async function runBroken(way: (typeof ways)[number][1], recoversOnRetry: boolean) {
        const host = hostOf(history(4));
        indexMessagesAfterOrdinal(db, SESSION, host.messages.slice(0, 2), 0);
        let retried = false;
        const source = {
            ...host,
            ...way(host, () => !retried || !recoversOnRetry),
        } as MessageReconciliationSource;
        const second = holdTimers(1000);
        try {
            scheduleReconciliation(db, SESSION, source);
            await settled();
            expect(getLastIndexedOrdinal(db, SESSION)).toBe(2);
            expect(second.held).toHaveLength(1);
            retried = true;
            await second.fire();
            return second.held.length;
        } finally {
            second.restore();
        }
    }

    for (const [name, way] of ways) {
        it(`is followed by one more: ${name}`, async () => {
            expect(await runBroken(way, true)).toBe(0);
            expect(indexedIds()).toEqual(["m-1", "m-2", "m-3", "m-4"]);
        });

        it(`rests after that one: ${name}`, async () => {
            expect(await runBroken(way, false)).toBe(0);
            expect(getLastIndexedOrdinal(db, SESSION)).toBeLessThan(4);
        });
    }

    it("is followed by one more after an undo as well", async () => {
        const host = hostOf(history(4));
        indexMessagesAfterOrdinal(db, SESSION, host.messages, 0);
        host.messages = [...host.messages.slice(0, 2), message("n-3", 3), message("n-4", 4)];
        let broken = true;
        const second = holdTimers(1000);
        try {
            scheduleClearAndReindex(
                db,
                SESSION,
                {
                    ...host,
                    readPage: (...args: Parameters<typeof host.readPage>) =>
                        broken && args[1] === 2 ? [] : host.readPage(...args),
                },
                "m-3",
            );
            await settled();
            expect(indexedIds()).toEqual(["m-1", "m-2"]);
            broken = false;
            await second.fire();
        } finally {
            second.restore();
        }
        expect(indexedIds()).toEqual(["m-1", "m-2", "n-3", "n-4"]);
    });

    it("covers a message that arrives while the run after an undo is going", async () => {
        const host = hostOf(history(4));
        indexMessagesAfterOrdinal(db, SESSION, host.messages, 0);
        host.messages = [...host.messages.slice(0, 2), message("n-3", 3)];
        const source = {
            ...host,
            getRevision: () => host.messages.length,
            readPage: (...args: Parameters<typeof host.readPage>) => {
                const page = host.readPage(...args);
                if (host.messages.length === 3) host.messages.push(message("n-4", 4));
                return page;
            },
        };
        scheduleClearAndReindex(db, SESSION, source, "m-3");
        await settled();
        expect(indexedIds()).toEqual(["m-1", "m-2", "n-3", "n-4"]);
    });
});

it("the run after a source that was not ready takes the newest source", async () => {
    const closed = hostOf(history(2));
    const open = hostOf(history(4));
    const later = holdTimers(60_000);
    try {
        const source = {
            ...closed,
            prepare: async () => {
                // The folder is opened again while its old reader still warms up.
                scheduleReconciliation(db, SESSION, open);
                return false;
            },
        };
        scheduleReconciliation(db, SESSION, source);
        await settled();
        expect(indexedIds()).toEqual([]);
        await later.fire();
    } finally {
        later.restore();
    }
    expect(indexedIds()).toEqual(["m-1", "m-2", "m-3", "m-4"]);
    expect(closed.runs).toBe(0);
});

it("a finished message that the host cannot place yet is left to a run", async () => {
    const host = hostOf(history(2));
    scheduleReconciliation(db, SESSION, host);
    await settled();
    host.messages = history(4);
    // A Pi branch whose positions cannot be placed gives no message at that moment.
    scheduleIncrementalIndex(db, SESSION, "m-4", () => null);
    await settled();
    expect(indexedIds()).toEqual(["m-1", "m-2", "m-3", "m-4"]);
});

describe("what proves another history", () => {
    it("is also the message in front of a page", () => {
        indexMessagesAfterOrdinal(db, SESSION, history(3), 0);
        const write = (id: string) => () =>
            indexMessagesAfterOrdinal(db, SESSION, [message("m-4", 4)], 3, 4, undefined, {
                ordinal: 3,
                id,
            });
        expect(write("x-3")).toThrow(MessageIndexDiverged);
        expect(indexedIds()).toEqual(["m-1", "m-2", "m-3"]);
        write("m-3")();
        expect(indexedIds()).toEqual(["m-1", "m-2", "m-3", "m-4"]);
    });

    it("is told to the worker, for a host that changes after the comparison", async () => {
        const file = hostFile();
        const real = createMessageIndexReconciler(db, () => false);
        let changed = false;
        const worker = Object.assign(Object.create(real) as Reconciler, {
            page: (input: Parameters<Reconciler["page"]>[0]) => {
                if (!changed) {
                    changed = true;
                    // Another process undoes the end of the chat and goes on.
                    file.remove(4);
                    file.append("n-4", "n-5", "n-6");
                }
                return real.page(input);
            },
        });
        try {
            file.append("m-1", "m-2", "m-3", "m-4");
            const messages = history(4);
            indexMessagesAfterOrdinal(db, SESSION, messages, 0);
            // The one-time comparison of the chat is over, so it cannot repair this later.
            db.prepare("INSERT INTO schema_migrations_meta(key,value) VALUES (?,'done')").run(
                messageIndexSweptKey(SESSION),
            );
            file.append("m-5", "m-6");
            scheduleReconciliation(db, SESSION, { ...file.reader, reconciliationWorker: worker });
            await settled();
            expect(changed).toBe(true);
            expect(indexedIds()).toEqual(file.ids());
        } finally {
            await real.stop();
            file.close();
        }
    });

    it("has to be found twice, because one search can see two states of the host", async () => {
        const host = hostOf(history(4));
        indexMessagesAfterOrdinal(db, SESSION, host.messages, 0);
        stampRows();
        let reads = 0;
        scheduleReconciliation(db, SESSION, {
            ...host,
            readIds: (...args: Parameters<typeof host.readIds>) =>
                reads++ === 0 ? ["torn"] : host.readIds(...args),
        });
        await settled();
        expect(reads).toBeGreaterThan(1);
        expect(countStamped()).toBe(4);
    });

    it("is not an older view of a branch", async () => {
        const host = hostOf(history(4));
        indexMessagesAfterOrdinal(db, SESSION, host.messages, 0);
        // The user went to another branch and then to another session, so only the branch
        // from before is left.
        host.messages = [...history(2), message("old-3", 3), message("old-4", 4)];
        scheduleReconciliation(db, SESSION, { ...host, hasCurrentView: () => false });
        await settled();
        expect(indexedIds()).toEqual(["m-1", "m-2", "m-3", "m-4"]);
        expect(getUndoneIndexBoundary(db, SESSION)).toBeNull();
    });
});

it("a count from before an undo by another process is not used again", async () => {
    const file = hostFile();
    try {
        file.append(...history(10).map((entry) => entry.id));
        const source = { ...file.reader, storePath: undefined };
        scheduleReconciliation(db, SESSION, source);
        await settled();
        expect(indexedIds()).toEqual(file.ids());
        file.remove(8);
        file.append("n-8", "n-9");
        scheduleReconciliation(db, SESSION, source);
        await settled();
        expect(indexedIds()).toEqual(file.ids());
    } finally {
        file.close();
    }
});

it("a chat goes on after the comparison of stored texts found another history", async () => {
    // An older version put a message of an undone history into the middle. The end is the
    // host's, so only the comparison finds it, and nothing touches the chat after that.
    const host = hostOf(history(150));
    const mixed = host.messages.map((entry) => (entry.ordinal === 70 ? message("x", 70) : entry));
    indexMessagesAfterOrdinal(db, SESSION, mixed, 0);
    scheduleReconciliation(db, SESSION, host);
    await settled();
    expect(getUndoneIndexBoundary(db, SESSION)).toBeNull();
    expect(indexedIds()).toEqual(host.messages.map((entry) => entry.id));
});
