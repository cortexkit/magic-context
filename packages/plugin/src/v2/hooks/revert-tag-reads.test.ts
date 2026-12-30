/// <reference types="bun-types" />

import { afterEach, beforeEach, expect, spyOn, test } from "bun:test";
import { getOrCreateSessionMeta, getTagsBySession } from "../../features/magic-context/storage";
import { initializeDatabase } from "../../features/magic-context/storage-db";
import {
    appendAutoSearchHintDecision,
    appendNoteNudgeAnchor,
    getAutoSearchHintDecisions,
    getNoteNudgeAnchors,
    getPersistedNoteNudge,
    getStrippedPlaceholderIds,
    setPersistedNoteNudgeTrigger,
    setStrippedPlaceholderIds,
} from "../../features/magic-context/storage-meta-persisted";
import {
    readReplayEnvelope,
    updateReplayDocument,
} from "../../features/magic-context/storage-replay-document";
import {
    freezeTemporalDecisions,
    getTemporalDecisions,
} from "../../features/magic-context/temporal-decisions";
import { HOST_SYSTEM_REPAIR } from "../../hooks/magic-context/served-shape-repair";
import { Database } from "../../shared/sqlite";
import { closeQuietly } from "../../shared/sqlite-helpers";
import type { V2StoreReader } from "../store-reader";
import { V2RevertMessageCleanup } from "./revert-message-state";

const SESSION = "ses-undo";
const TAGS = 20_000;
const REMOVED = ["msg_19999", "msg_20000"];

let db: Database;

beforeEach(() => {
    db = new Database(":memory:");
    initializeDatabase(db);
    getOrCreateSessionMeta(db, SESSION);
});

afterEach(() => closeQuietly(db));

/** One open folder: it saw the stage, and `commit` handles the committed undo of `REMOVED`. */
function openFolder(): { commit(): void } {
    const reader = {
        hostIdentity: () => "host-store",
        revertSuffix: () => ({
            predecessor: { id: "msg_19998", seq: 19_998 },
            messageIDs: REMOVED,
        }),
        removedRevertMessages: () => new Set(REMOVED),
        close: () => {},
    } satisfies Pick<
        V2StoreReader,
        "hostIdentity" | "revertSuffix" | "removedRevertMessages" | "close"
    >;
    const cleanup = new V2RevertMessageCleanup(() => reader as unknown as V2StoreReader);
    cleanup.captureStageProof(SESSION, REMOVED[0]);
    return {
        commit: () => expect(cleanup.pruneOnCommit(db, SESSION, REMOVED[0], false)).toBe(true),
    };
}

/** Count the rows that statements return and the write transactions that `run` opens. */
function observe(run: () => void): { rows: number; writeTransactions: number } {
    const seen = { rows: 0, writeTransactions: 0 };
    const prepare = db.prepare.bind(db);
    const exec = db.exec.bind(db);
    const prepareSpy = spyOn(db, "prepare").mockImplementation((sql: string) => {
        const statement = prepare(sql);
        const all = statement.all.bind(statement);
        const get = statement.get.bind(statement);
        statement.all = (...args) => {
            const rows = all(...args);
            seen.rows += rows.length;
            return rows;
        };
        statement.get = (...args) => {
            const row = get(...args);
            if (row != null) seen.rows++;
            return row;
        };
        return statement;
    });
    const execSpy = spyOn(db, "exec").mockImplementation((sql: string) => {
        if (sql.startsWith("BEGIN IMMEDIATE")) seen.writeTransactions++;
        return exec(sql);
    });
    try {
        run();
    } finally {
        prepareSpy.mockRestore();
        execSpy.mockRestore();
    }
    return seen;
}

/** Odd messages have a text tag, even messages a tool tag. */
function seedTags(): void {
    db.prepare(
        `WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < ?)
         INSERT INTO tags (session_id, message_id, type, status, byte_size, tag_number, tool_owner_message_id)
         SELECT ?, CASE WHEN i % 2 THEN 'msg_' || i || ':p0' ELSE 'call_' || i END,
                CASE WHEN i % 2 THEN 'message' ELSE 'tool' END, 'compacted', 10, i,
                CASE WHEN i % 2 THEN NULL ELSE 'msg_' || i END FROM n`,
    ).run(TAGS, SESSION);
}

test("an undo of two messages does not read every tag of the session", () => {
    seedTags();
    const folder = openFolder();

    const { rows, writeTransactions } = observe(folder.commit);

    expect(getTagsBySession(db, SESSION).at(-1)?.tagNumber).toBe(TAGS - 2);
    expect(writeTransactions).toBe(1);
    expect(rows).toBeLessThan(50);
});

test("the second open folder finds nothing to remove and takes no write lock", () => {
    seedTags();
    const [first, second] = [openFolder(), openFolder()];
    first.commit();

    const { rows, writeTransactions } = observe(second.commit);

    expect(getTagsBySession(db, SESSION)).toHaveLength(TAGS - 2);
    expect({ writeTransactions, fewRows: rows < 50 }).toEqual({
        writeTransactions: 0,
        fewRows: true,
    });
});

test("a committed undo removes only the repaired shapes belonging to removed system rows", () => {
    const removed = `${HOST_SYSTEM_REPAIR}${REMOVED[0]}`;
    const retained = `${HOST_SYSTEM_REPAIR}msg_19998`;
    const kept = { [retained]: [{ index: 0, text: "live instructions" }] };
    expect(
        updateReplayDocument(db, SESSION, (doc) => {
            doc.version = 2;
            doc.servedShapeRepair = {
                ...kept,
                [removed]: [{ index: 0, text: "undone instructions" }],
            };
            return true;
        }),
    ).toBe(true);
    openFolder().commit();
    expect(readReplayEnvelope(db, SESSION).servedShapeRepair).toEqual(kept);
});

test("an undo keeps tags that only look like those of a removed message", () => {
    const [removed] = REMOVED;
    const insert = db.prepare(
        `INSERT INTO tags (session_id, message_id, type, status, byte_size, tag_number, tool_owner_message_id)
         VALUES (?, ?, ?, 'active', 10, ?, ?)`,
    );
    insert.run(SESSION, "msg_1:p0", "message", 1, null);
    insert.run(SESSION, `${removed}0:p0`, "message", 2, null);
    insert.run(SESSION, removed, "tool", 3, null);
    insert.run(SESSION, `${removed}:p0`, "message", 4, null);
    insert.run("ses-fork", `${removed}:p0`, "message", 1, null);
    insert.run("ses-fork", "call", "tool", 2, removed);

    openFolder().commit();

    // The tool call without an owner has the removed message's id as its call id. The
    // other session has the same messages under the numbers this session gave to others.
    expect(getTagsBySession(db, SESSION).map(({ tagNumber }) => tagNumber)).toEqual([1, 2, 3]);
    expect(getTagsBySession(db, "ses-fork")).toHaveLength(2);
});

const id = REMOVED[1];
const insertTag = (messageID: string, type: string, owner: string | null) =>
    db
        .prepare(
            `INSERT INTO tags (session_id, message_id, type, status, byte_size, tag_number, tool_owner_message_id)
             VALUES (?, ?, ?, 'active', 10, 1, ?)`,
        )
        .run(SESSION, messageID, type, owner);
const tagCount = () => getTagsBySession(db, SESSION).length;

// Each kind alone must still cause the cleanup.
test.each<[string, () => unknown, () => number]>([
    ["tag without a suffix", () => insertTag(id, "message", null), tagCount],
    ["text tag", () => insertTag(`${id}:p0`, "message", null), tagCount],
    ["file tag", () => insertTag(`${id}:file1`, "file", null), tagCount],
    ["tool tag", () => insertTag("call", "tool", id), tagCount],
    [
        "temporal decision",
        () => freezeTemporalDecisions(db, SESSION, new Map([[id, ""]])),
        () => [...getTemporalDecisions(db, SESSION)].length,
    ],
    [
        "stripped placeholder",
        () => setStrippedPlaceholderIds(db, SESSION, new Set([id])),
        () => getStrippedPlaceholderIds(db, SESSION).size,
    ],
    [
        "note anchor",
        () => appendNoteNudgeAnchor(db, SESSION, id, "note"),
        () => getNoteNudgeAnchors(db, SESSION).length,
    ],
    [
        "note trigger",
        () => setPersistedNoteNudgeTrigger(db, SESSION, id),
        () => (getPersistedNoteNudge(db, SESSION).triggerMessageId ? 1 : 0),
    ],
    [
        "search hint",
        () =>
            appendAutoSearchHintDecision(db, SESSION, {
                messageId: id,
                decision: "no-hint",
                reason: "empty",
            }),
        () => getAutoSearchHintDecisions(db, SESSION).length,
    ],
])("an undo removes a %s when nothing else is left", (_, seed, count) => {
    seed();
    expect(count()).toBe(1);
    openFolder().commit();
    expect(count()).toBe(0);
});
