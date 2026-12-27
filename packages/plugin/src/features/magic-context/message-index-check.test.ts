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
import {
    renderSearchArchive,
    renderSearchArchiveOffThread,
} from "../../tools/ctx-expand/search-archive";
import { createV2RawMessageReader } from "../../v2/hooks/store";
import { V2StoreReader } from "../../v2/store-reader";
import {
    backfillMessageFtsRowidMapBatch,
    getMessageFtsRowidMapBackfillProgress,
} from "./message-fts-rowid-map";
import {
    getDirtyIndexFloor,
    indexMessagesAfterOrdinal,
    indexSingleMessage,
    MESSAGE_INDEX_MAX_FTS_BYTES,
    markMessageIndexDirty,
    messageIndexSweptKey,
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
import { type SweepHost, sweepSearchTexts } from "./message-index-sweep";
import {
    findKeptOrdinal,
    markMessagesUndone,
    removeUndoneRows,
    type UndoneRemovalProgress,
} from "./message-index-undo";
import { searchMessageHistory } from "./search";

/*
 * What the message index must hold, checked where the existing tests of undo and
 * edits do not look.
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

    it("when the process stops while the host's store cannot be read yet", async () => {
        // The next attempt follows after a minute.
        scheduleIncrementalIndex(
            db,
            SESSION,
            "m-5",
            Object.assign(() => edited(5), { prepare: async () => false }),
        );
        await settled();
        await restart(hostWith([5]));
        expect(found("secretword5")).toEqual([]);
        expect(found("edited")).toEqual(["m-5"]);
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

    it("a search row that v0.49.162 left behind a recorded edit is replaced", async () => {
        // A repair of v0.49.162 rewrote only its first page. For a later message it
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

    /**
     * Versions up to 0.49.162 added a second row when they wrote a message without a
     * recorded source again, and mapped that one. Rows from before the map, like the
     * first one here, get their entry from the backfill.
     */
    describe.each([
        ["the second row is mapped already", true],
        ["both rows are older than the map", false],
    ])("a second search row of one message: %s", (_, secondIsMapped) => {
        beforeEach(() => {
            const second = db
                .prepare(
                    `INSERT INTO message_history_fts (session_id, message_ordinal, message_id, role, content)
                     VALUES (?, 205, 'm-205', 'user', ?)`,
                )
                .run(SESSION, oldText(205)) as { lastInsertRowid: number | bigint };
            // The first row is the older one, so its text is the outdated one.
            db.prepare(
                "UPDATE message_history_fts SET content = 'outdatedword' WHERE session_id = ? AND message_id = 'm-205' AND rowid != ?",
            ).run(SESSION, second.lastInsertRowid);
            db.prepare("DELETE FROM message_fts_rowid_map").run();
            if (secondIsMapped)
                db.prepare("INSERT INTO message_fts_rowid_map VALUES (?, 205, ?, NULL)").run(
                    SESSION,
                    second.lastInsertRowid,
                );
            db.exec(
                "UPDATE message_fts_rowid_map_backfill_state SET completed = 0, watermark_rowid = 0",
            );
            while (!backfillMessageFtsRowidMapBatch(db).completed);
        });

        it("goes when the map is filled, and the newer one stays", () => {
            expect(found("outdatedword")).toEqual([]);
            expect(found("secretword205")).toEqual(["m-205"]);
        });

        it("leaves nothing behind an edit or an undo", async () => {
            expect(await indexSingleMessageOffThread(db, SESSION, edited(205))).toBe(true);
            expect([...found("secretword205"), ...found("outdatedword")]).toEqual([]);
            scheduleClearAndReindex(db, SESSION, hostWith([], 200), "m-201");
            await settled();
            expect(found("edited")).toEqual([]);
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
    // The archive of a file store is read by a worker, which can't know about the undo.
    const archiveOffThread = () =>
        renderSearchArchiveOffThread(db, SESSION, 205, 205, 10_000, true);
    expect(await archiveOffThread()).toContain("secretword205");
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
        expect(await archiveOffThread()).toBeNull();
    } finally {
        other.exec("ROLLBACK");
        other.close();
    }
});

it.skipIf(!canCountFileReads)(
    "does not walk a long OpenCode 2 chat when the undone message was not indexed yet",
    async () => {
        const count = 20_000;
        const path = join(root, "opencode2.db");
        const raw = openTestDb(path);
        raw.exec(`PRAGMA journal_mode=WAL;
                CREATE TABLE session_message (id TEXT PRIMARY KEY, session_id TEXT, type TEXT, seq INTEGER, time_created INTEGER, data TEXT);
                CREATE INDEX session_message_seq ON session_message(session_id,seq);
                CREATE INDEX session_message_type ON session_message(session_id,type,seq);`);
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
        // The comparison of stored texts reads the whole index once, in the worker.
        db.prepare("INSERT INTO schema_migrations_meta(key,value) VALUES (?,'done')").run(
            messageIndexSweptKey(SESSION),
        );
        const worker = createMessageIndexReconciler(db, () => false);
        // Only reads of this thread: the worker loads its code meanwhile.
        const mainThreadIo = `/proc/${process.pid}/task/${process.pid}/io`;
        const pagesRead = () =>
            Number(/^syscr: (\d+)$/m.exec(readFileSync(mainThreadIo, "utf8"))?.[1]);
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

describe("the one-time comparison of stored texts", () => {
    /** Leave the old text in the search row of a message whose source is recorded as edited. */
    function outdate(...ordinals: number[]): void {
        for (const ordinal of ordinals) {
            indexSingleMessage(db, SESSION, edited(ordinal));
            db.prepare(
                "UPDATE message_history_fts SET content = ? WHERE session_id = ? AND message_id = ?",
            ).run(oldText(ordinal), SESSION, `m-${ordinal}`);
        }
    }

    const progress = () =>
        (
            db
                .prepare("SELECT value FROM schema_migrations_meta WHERE key = ?")
                .get(messageIndexSweptKey(SESSION)) as { value: string } | null
        )?.value;

    /** All steps of the comparison, without the pauses between them. */
    function sweep(readMessage: SweepHost["readMessage"]) {
        let repaired = 0;
        for (;;) {
            const step = sweepSearchTexts(db, SESSION, { readMessage });
            repaired += step.repaired;
            if (step.state !== "more") return { state: step.state, repaired };
        }
    }

    it("reads only the messages that differ, and only once per chat", async () => {
        outdate(5, 205);
        const reads: string[] = [];
        const host = hostWith([5, 205]);
        const readPage = host.readPage;
        host.readPage = (session, after, limit, through) => {
            reads.push(`${after + 1}+${limit}`);
            return readPage(session, after, limit, through);
        };
        await restart(host);
        expect([...found("secretword5"), ...found("secretword205")]).toEqual([]);
        expect(found("edited").sort()).toEqual(["m-205", "m-5"]);
        // The first read compares the end of the index.
        expect(reads).toEqual([`${MESSAGES}+1`, "5+1", "205+1"]);
        expect(progress()).toBe("done");

        outdate(7);
        reads.length = 0;
        await restart(host);
        expect(reads).toEqual([`${MESSAGES}+1`]);
    });

    it("goes on where a stopped one ended", async () => {
        outdate(5, 205);
        db.prepare("INSERT INTO schema_migrations_meta(key,value) VALUES (?,'100')").run(
            messageIndexSweptKey(SESSION),
        );
        await restart(hostWith([5, 205]));
        expect(found("secretword5")).toEqual(["m-5"]);
        expect(found("secretword205")).toEqual([]);
        expect(progress()).toBe("done");
    });

    it("saves its position after each page", () => {
        const large = "word ".repeat(12_000).trim();
        const messages = Array.from({ length: 12 }, (_, i) => message(i + 1, `${large} ${i}`));
        indexMessagesAfterOrdinal(db, OTHER, messages, 0);
        // A step also ends after 25 ms. Only the size counts here.
        const clock = spyOn(performance, "now").mockReturnValue(0);
        const positions: string[] = [];
        try {
            for (let state = "more"; state === "more"; ) {
                state = sweepSearchTexts(db, OTHER, {
                    readMessage: () => {
                        throw new Error("nothing differs, so nothing may be read");
                    },
                }).state;
                positions.push(
                    (
                        db
                            .prepare("SELECT value FROM schema_migrations_meta WHERE key = ?")
                            .get(messageIndexSweptKey(OTHER)) as { value: string }
                    ).value,
                );
            }
        } finally {
            clock.mockRestore();
        }
        // Five messages of 60 kB pass the limit of 256 KiB.
        expect(positions).toEqual(["5", "10", "done"]);
    });

    it("waits for the rowid map, and does not take a large message for a lost one", async () => {
        const large = "large ".repeat(MESSAGE_INDEX_MAX_FTS_BYTES / 6 + 1);
        indexSingleMessage(db, SESSION, message(7, large, 2));
        db.exec("UPDATE message_fts_rowid_map_backfill_state SET completed = 0");
        const never = () => {
            throw new Error("nothing differs, so nothing may be read");
        };
        expect(sweep(never).state).toBe("waiting");
        expect(progress()).toBeUndefined();
        db.exec("UPDATE message_fts_rowid_map_backfill_state SET completed = 1");
        expect(sweep(never)).toEqual({ state: "done", repaired: 0 });
    });

    it("removes outdated text of a message that the host no longer has", () => {
        outdate(205);
        expect(sweep(() => null).repaired).toBe(1);
        expect(found("secretword205")).toEqual([]);
    });

    it("does not put back a text that another process replaced meanwhile", () => {
        outdate(205);
        sweep(() => {
            indexSingleMessage(db, SESSION, message(205, "newest words", 3));
            return edited(205);
        });
        expect(found("newest")).toEqual(["m-205"]);
        expect(found("edited")).toEqual([]);
    });

    it("starts over when an undo stops it", async () => {
        outdate(5);
        const host = hostWith([5], 200);
        scheduleReconciliation(db, SESSION, hostWith([5]));
        scheduleClearAndReindex(db, SESSION, host, "m-201");
        await settled();
        expect(found("secretword5")).toEqual([]);
        expect(progress()).toBe("done");
    });

    it("runs in the worker on OpenCode 2", async () => {
        outdate(5, 205);
        const path = join(root, "opencode2.db");
        const raw = openTestDb(path);
        raw.exec(`PRAGMA journal_mode=WAL;
            CREATE TABLE session_message (id TEXT PRIMARY KEY, session_id TEXT, type TEXT, seq INTEGER, time_created INTEGER, data TEXT);
            CREATE INDEX session_message_seq ON session_message(session_id,seq);`);
        for (const { id, ordinal, role } of history()) {
            const text = [5, 205].includes(ordinal) ? `edited ${ordinal}` : oldText(ordinal);
            raw.prepare("INSERT INTO session_message VALUES (?,?,?,?,?,?)").run(
                id,
                SESSION,
                role,
                ordinal,
                ordinal,
                JSON.stringify(role === "user" ? { text } : { content: [{ type: "text", text }] }),
            );
        }
        const worker = createMessageIndexReconciler(db, () => false);
        const texts: string[] = [];
        const prepare = db.prepare.bind(db);
        const log = spyOn(db, "prepare").mockImplementation(((sql: string) => {
            if (/fts\.content/.test(sql)) texts.push(sql);
            return prepare(sql);
        }) as typeof db.prepare);
        try {
            scheduleReconciliation(db, SESSION, {
                ...createV2RawMessageReader(() => new V2StoreReader(path), path),
                reconciliationWorker: worker,
            });
            await settled();
            expect(texts).toEqual([]);
        } finally {
            log.mockRestore();
            await worker.stop();
            raw.close();
        }
        expect([...found("secretword5"), ...found("secretword205")]).toEqual([]);
        expect(progress()).toBe("done");
    });
});

it("a page read before another process marked a failed edit does not take the mark back", async () => {
    const other = openTestDb(join(root, "context.db"));
    try {
        // This process repairs everything from message 1 on.
        db.transaction(() => markMessageIndexDirty(db, SESSION, 1)).immediate();
        const host = hostWith([]);
        const present = hostWith([50]);
        const readPage = host.readPage;
        let raced = false;
        host.readPage = (session, after, limit, through) => {
            const page = (raced ? present.readPage : readPage)(session, after, limit, through);
            if (limit > 1 && !raced) {
                raced = true;
                // Message 50 is edited now. The other process marks it and stops.
                markMessageIndexDirty(other, SESSION, 50);
            }
            return page;
        };
        await touchAgain(host);
        expect(raced).toBe(true);
        expect(found("secretword50")).toEqual([]);
        expect(getDirtyIndexFloor(db, SESSION)).toBeNull();
    } finally {
        other.close();
    }
});

it("a position without an indexed message is no difference", async () => {
    // Source rows are missing for some positions, among them the ones asked first.
    db.prepare(
        "DELETE FROM message_history_source WHERE session_id = ? AND message_ordinal IN (150, 149, 148, 120)",
    ).run(SESSION);
    expect(findKeptOrdinal(db, SESSION, 150, (_id, ordinal) => ordinal <= 147)).toBe(147);
    expect(findKeptOrdinal(db, SESSION, 150, (_id, ordinal) => ordinal <= 60)).toBe(60);
    expect(findKeptOrdinal(db, SESSION, 150, () => false)).toBe(0);
});
