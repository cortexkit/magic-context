/// <reference types="bun-types" />

import { afterEach, beforeEach, expect, it } from "bun:test";
import { join } from "node:path";
import { indexMessagesAfterOrdinal } from "../../features/magic-context/message-index";
import {
    __resetMessageIndexAsyncForTests,
    getMessageIndexQueueHeapStats,
} from "../../features/magic-context/message-index-async";
import { searchMessageHistory } from "../../features/magic-context/search";
import { setBootQuietPeriodForTests } from "../../plugin/boot-quiet";
import type { Database } from "../../shared/sqlite";
import { openTestDatabase } from "../../shared/test-db";
import { cleanupTestTempDir, createTestTempDir } from "../../shared/test-temp-dir";
import { createEventHook } from "./hook-handlers";
import { setRawMessageProvider } from "./read-session-chunk";
import type { RawMessage } from "./read-session-raw";

const SESSION = "ses-part-events";
let root: string;
let db: Database;

beforeEach(async () => {
    setBootQuietPeriodForTests(null);
    __resetMessageIndexAsyncForTests();
    root = createTestTempDir("part-events-").dir;
    db = await openTestDatabase(join(root, "context.db"));
});
afterEach(() => {
    __resetMessageIndexAsyncForTests();
    db.close();
    cleanupTestTempDir(root);
});

async function settled(): Promise<void> {
    while (
        getMessageIndexQueueHeapStats().queueLength > 0 ||
        getMessageIndexQueueHeapStats().activeSessionLocks > 0
    )
        await new Promise<void>((resolve) => setTimeout(resolve, 1));
}

const eventHook = (readIncrementalMessage?: () => RawMessage | null) =>
    createEventHook({
        eventHandler: async () => {},
        contextUsageMap: new Map(),
        db,
        liveModelBySession: new Map(),
        variantBySession: new Map(),
        agentBySession: new Map(),
        sessionDirectoryBySession: new Map(),
        historyRefreshSessions: new Set(),
        deferredHistoryRefreshSessions: new Set(),
        systemPromptRefreshSessions: new Set(),
        pendingMaterializationSessions: new Set(),
        deferredMaterializationSessions: new Set(),
        lastHeuristicsTurnId: new Map(),
        client: undefined as never,
        readIncrementalMessage,
    });

/*
 * OpenCode 1 changes the text of a finished message with
 * `PATCH` or `DELETE /session/:id/message/:messageID/part/:partID`, and an undo to a
 * part removes the parts behind it. Session.updatePart and Session.removePart
 * publish only the part event for this, never `message.updated`.
 */
it.each([
    [
        "message.part.updated",
        {
            time: 2,
            part: {
                id: "p-2",
                sessionID: SESSION,
                messageID: "m-1",
                type: "text",
                text: "replacement",
            },
        },
        [
            { type: "text", text: "kept words" },
            { type: "text", text: "replacement" },
        ],
    ],
    [
        "message.part.removed",
        { sessionID: SESSION, messageID: "m-1", partID: "p-2" },
        [{ type: "text", text: "kept words" }],
    ],
])("the old text of a finished message is gone after %s", async (type, properties, parts) => {
    const first: RawMessage = {
        id: "m-1",
        ordinal: 1,
        role: "user",
        parts: [
            { type: "text", text: "kept words" },
            { type: "text", text: "secretword" },
        ],
        version: 1,
    };
    let current = first;
    const clearProvider = setRawMessageProvider(SESSION, { readMessages: () => [current] });
    const hook = eventHook();
    const found = (query: string) =>
        searchMessageHistory(db, {
            sessionId: SESSION,
            query,
            probes: [],
            limit: 10,
            collectDiagnostics: false,
            dateRange: null,
        }).results.map((hit) => hit.messageId);
    try {
        indexMessagesAfterOrdinal(db, SESSION, [first], 0);
        expect(found("secretword")).toEqual(["m-1"]);
        current = { ...first, parts };
        await hook({ event: { type, properties } });
        await settled();
        // The chat goes on, which gives reconciliation a chance as well.
        await hook({
            event: { type: "session.idle", properties: { sessionID: SESSION } },
        });
        await settled();
        expect(found("kept")).toEqual(["m-1"]);
        expect(found("secretword")).toEqual([]);
    } finally {
        clearProvider();
    }
});

it("a part event costs no read while the answer is being written", async () => {
    let reads = 0;
    const answer: RawMessage = {
        id: "m-1",
        ordinal: 1,
        role: "assistant",
        parts: [{ type: "text", text: "finished words" }],
        version: 1,
    };
    const clearProvider = setRawMessageProvider(SESSION, { readMessages: () => [answer] });
    const hook = eventHook(() => {
        reads++;
        return answer;
    });
    const updated = (info: object) =>
        hook({
            event: {
                type: "message.updated",
                properties: { info: { id: "m-1", sessionID: SESSION, role: "assistant", ...info } },
            },
        });
    const part = (type = "text") =>
        hook({
            event: {
                type: "message.part.updated",
                properties: {
                    part: { id: "p-1", sessionID: SESSION, messageID: "m-1", type, text: "w" },
                },
            },
        });
    try {
        await updated({ time: { created: 1 } });
        for (let i = 0; i < 50; i++) await part();
        expect(getMessageIndexQueueHeapStats().incrementalTimers).toBe(0);
        await updated({ time: { created: 1, completed: 2 }, finish: "stop" });
        await settled();
        expect(reads).toBe(1);
        // A tool part has no text to find, and several changes become one write.
        await part("tool");
        expect(getMessageIndexQueueHeapStats().incrementalTimers).toBe(0);
        for (let i = 0; i < 5; i++) await part();
        await settled();
        expect(reads).toBe(2);
    } finally {
        clearProvider();
    }
});
