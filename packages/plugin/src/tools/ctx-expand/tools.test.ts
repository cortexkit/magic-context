import { afterEach, beforeEach, describe, expect, it } from "bun:test";
import {
    appendCompartments,
    replaceAllCompartments,
} from "../../features/magic-context/compartment-storage";
import { indexMessagesAfterOrdinal } from "../../features/magic-context/message-index";
import { runMigrations } from "../../features/magic-context/migrations";
import { initializeDatabase } from "../../features/magic-context/storage-db";
import { insertTag, markTagDropped } from "../../features/magic-context/storage-tags";
import { setRawMessageProvider } from "../../hooks/magic-context/read-session-chunk";
import { Database } from "../../shared/sqlite";
import { closeQuietly } from "../../shared/sqlite-helpers";
import { createCtxSearchTools } from "../ctx-search/tools";
import { renderSearchArchive } from "./search-archive";
import { createCtxExpandTools } from "./tools";

const toolContext = { sessionID: "ses-expand-validation" } as never;
const tools = createCtxExpandTools({ db: {} as never });

function createTestDb(): Database {
    const db = new Database(":memory:");
    initializeDatabase(db);
    runMigrations(db);
    return db;
}

describe("ctx_expand ordinal validation", () => {
    it("rejects zero and fractional message ordinals", async () => {
        expect(await tools.ctx_expand.execute({ message: 0 }, toolContext)).toBe(
            "Error: message must be a positive integer.",
        );
        expect(await tools.ctx_expand.execute({ message: 1.5 }, toolContext)).toBe(
            "Error: message must be a positive integer.",
        );
    });

    it("rejects zero and fractional range ordinals", async () => {
        const error =
            "Error: provide either message=<ordinal>, or start and end (positive integers, start <= end).";
        expect(await tools.ctx_expand.execute({ start: 0, end: 1 }, toolContext)).toBe(error);
        expect(await tools.ctx_expand.execute({ start: 1.5, end: 2 }, toolContext)).toBe(error);
        expect(await tools.ctx_expand.execute({ start: 1, end: 2.5 }, toolContext)).toBe(error);
    });
});

describe("ctx_expand required-all filler", () => {
    let db: Database;
    let expandTools: ReturnType<typeof createCtxExpandTools>;

    afterEach(() => {
        closeQuietly(db);
    });

    beforeEach(() => {
        db = createTestDb();
        expandTools = createCtxExpandTools({ db });
    });

    it("matches the clean call for every mode when unused fields are filled", async () => {
        const session = { sessionID: "ses-expand-filler" } as never;
        const rangeClean = await expandTools.ctx_expand.execute({ start: 1, end: 3 }, session);
        const rangeFiller = await expandTools.ctx_expand.execute(
            { start: 1, end: 3, message: 0, verbose: false },
            session,
        );
        const verboseClean = await expandTools.ctx_expand.execute(
            { start: 1, end: 3, verbose: true },
            session,
        );
        const verboseFiller = await expandTools.ctx_expand.execute(
            { start: 1, end: 3, verbose: true, message: 0 },
            session,
        );
        const messageClean = await expandTools.ctx_expand.execute({ message: 2 }, session);
        const messageFiller = await expandTools.ctx_expand.execute(
            { message: 2, start: 0, end: 0, verbose: false },
            session,
        );

        expect(rangeFiller).toBe(rangeClean);
        expect(verboseFiller).toBe(verboseClean);
        expect(messageFiller).toBe(messageClean);
        expect(rangeClean).toContain("No messages found in range 1-3");
        expect(verboseClean).toContain("No messages found in range 1-3");
        expect(messageClean).toContain("No message at ordinal 2");
    });
});

describe("ctx_expand search archive", () => {
    it("recovers a search citation after host history is pruned in every ordinal mode", async () => {
        const db = createTestDb();
        const sessionId = "ses-expand-pruned";
        const original = [
            {
                ordinal: 1,
                id: "old-1",
                role: "user",
                parts: [{ type: "text", text: "ckdev-mutate 0.9.2 was sent by Ada" }],
            },
            {
                ordinal: 2,
                id: "old-2",
                role: "assistant",
                parts: [{ type: "text", text: "The sender was Ada, not the current user" }],
            },
            {
                ordinal: 3,
                id: "current",
                role: "user",
                parts: [{ type: "text", text: "Unrelated surviving message" }],
            },
        ];
        indexMessagesAfterOrdinal(db, sessionId, original, 0);
        replaceAllCompartments(db, sessionId, [
            {
                sequence: 1,
                startMessage: 1,
                endMessage: 3,
                title: "Earlier conversation",
                content: "Summary",
                p1: "Summary",
            },
        ]);
        let available = original.slice(2);
        const unregister = setRawMessageProvider(sessionId, {
            readMessages: () => available,
            readMessageIdOrdinalsForRangeOffThread: async (from, to) =>
                new Map(
                    available
                        .filter((message) => message.ordinal >= from && message.ordinal <= to)
                        .map((message) => [message.id, message.ordinal]),
                ),
        });
        try {
            const context = { sessionID: sessionId } as never;
            const search = createCtxSearchTools({
                db,
                resolveProjectPath: () => "git:archive-test",
                memoryEnabled: false,
                embeddingEnabled: false,
            });
            const hit = await search.ctx_search.execute(
                { query: "ckdev-mutate", sources: ["message"], limit: 4 },
                context,
            );
            expect(hit).toContain("ordinal=1");
            expect(hit).toContain("ctx_expand returns indexed text from the search archive only");
            const expand = createCtxExpandTools({ db }).ctx_expand;
            for (const args of [
                { message: 1 },
                { start: 1, end: 3 },
                { start: 1, end: 3, verbose: true },
            ]) {
                const text = await expand.execute(args, context);
                expect(text).toStartWith("From the search archive:");
                expect(text).toContain("[1] U: ckdev-mutate 0.9.2 was sent by Ada");
                expect(text).toContain("no surrounding messages or tool output");
                expect(text).not.toContain("Unrelated surviving message");
                expect(text).not.toContain("No messages found");
            }
            expect(await expand.execute({ message: 3 }, context)).toContain("full recovery:");
            expect(await expand.execute({ start: 4, end: 5 }, context)).toContain(
                "entirely within the live tail",
            );
            available = [{ ...original[2]!, ordinal: 1 }];
            const renumbered = await expand.execute({ message: 1 }, context);
            expect(renumbered).toContain("[1] U: ckdev-mutate 0.9.2 was sent by Ada");
            expect(renumbered).not.toContain("Unrelated surviving message");
        } finally {
            unregister();
            closeQuietly(db);
        }
    });

    it("bounds archived ranges and excludes other sessions, with a continuation", () => {
        const db = createTestDb();
        const sessionId = "ses-archive-budget";
        const unregister = setRawMessageProvider(sessionId, { readMessages: () => [] });
        try {
            const messages = [1, 2, 3].map((ordinal) => ({
                ordinal,
                id: `m${ordinal}`,
                role: "user",
                parts: [{ type: "text", text: `archived text ${ordinal}` }],
            }));
            indexMessagesAfterOrdinal(db, sessionId, messages, 0);
            indexMessagesAfterOrdinal(
                db,
                "ses-other",
                [{ ...messages[0]!, parts: [{ type: "text", text: "PRIVATE OTHER SESSION" }] }],
                0,
            );
            const text = renderSearchArchive(db, sessionId, 1, 3, 1);
            expect(text).toContain("[1] U: archived text 1");
            expect(text).not.toContain("archived text 2");
            expect(text).not.toContain("PRIVATE OTHER SESSION");
            expect(text).toContain("ctx_expand(start=2, end=3)");
            expect(renderSearchArchive(db, sessionId, 4, 5, 100)).toBeNull();
        } finally {
            unregister();
            closeQuietly(db);
        }
    });
});

describe("ctx_expand live tail", () => {
    for (const kind of ["tool", "file"] as const) {
        it(`opens a ${kind}-only dropped range without calling its present text a search hit`, async () => {
            const db = createTestDb();
            const sessionId = `ses-live-${kind}`;
            const messages = [
                {
                    ordinal: 1,
                    id: "earlier",
                    role: "user",
                    parts: [{ type: "text", text: "Earlier" }],
                },
                {
                    ordinal: 2,
                    id: "owner",
                    role: kind === "tool" ? "assistant" : "user",
                    parts: [
                        { type: "text", text: "partneedle text still on the request" },
                        kind === "tool"
                            ? {
                                  type: "tool",
                                  tool: "bash",
                                  callID: "call-only",
                                  state: {
                                      status: "completed",
                                      input: { command: "pwd" },
                                      output: "original tool output",
                                  },
                              }
                            : {
                                  type: "file",
                                  filename: "original.png",
                                  mime: "image/png",
                                  url: "file:///original.png",
                              },
                    ],
                },
            ];
            const unregister = setRawMessageProvider(sessionId, {
                readMessages: () => messages,
                readMessageIdOrdinalsForRangeOffThread: async () => new Map([["owner", 2]]),
            });
            try {
                const context = { sessionID: sessionId } as never;
                indexMessagesAfterOrdinal(db, sessionId, messages, 0);
                replaceAllCompartments(db, sessionId, [
                    {
                        sequence: 0,
                        startMessage: 1,
                        endMessage: 1,
                        title: "Earlier",
                        content: "Earlier",
                    },
                ]);
                insertTag(db, sessionId, "owner:p0", "message", 50, 1);
                if (kind === "tool")
                    insertTag(db, sessionId, "call-only", "tool", 50, 2, 0, "bash", 0, "owner");
                else insertTag(db, sessionId, "owner:file1", "file", 50, 2);
                markTagDropped(db, sessionId, 2);
                const search = createCtxSearchTools({
                    db,
                    resolveProjectPath: () => "git:messages",
                    memoryEnabled: false,
                    embeddingEnabled: false,
                }).ctx_search;
                const found = await search.execute(
                    { query: "partneedle", sources: ["message"] },
                    context,
                );
                expect(found).not.toContain("ordinal=2");
                const expand = createCtxExpandTools({ db }).ctx_expand;
                const expanded = await expand.execute({ start: 2, end: 2, verbose: true }, context);
                expect(expanded).toContain("partneedle text still on the request");
                expect(expanded).toContain(kind === "tool" ? "bash" : "original.png");
            } finally {
                unregister();
                closeQuietly(db);
            }
        });
    }

    async function withRangeFixture(
        summarized: boolean,
        check: (
            read: (start: number, end: number, verbose?: boolean) => Promise<string>,
        ) => Promise<void>,
        withUnresolved = false,
    ) {
        const sessionId = "ses-expand-live-tail";
        const db = createTestDb();
        const messages = ["earlier raw text", "dropped raw text", "present raw text"].map(
            (text, index) => ({
                ordinal: index + 1,
                id: `live-${index + 1}`,
                role: "user",
                parts: [{ type: "text", text }],
            }),
        );
        const unregister = setRawMessageProvider(sessionId, {
            readMessages: () => messages,
            readMessageIdOrdinalsForRangeOffThread: async (start, end) =>
                new Map(
                    messages
                        .filter(({ ordinal }) => ordinal >= start && ordinal <= end)
                        .map(({ id, ordinal }) => [id, ordinal]),
                ),
        });
        try {
            if (summarized)
                replaceAllCompartments(db, sessionId, [
                    {
                        sequence: 1,
                        startMessage: 1,
                        endMessage: 1,
                        title: "Earlier",
                        content: "Earlier",
                        p1: "Earlier",
                    },
                ]);
            if (withUnresolved) {
                appendCompartments(db, sessionId, [
                    {
                        sequence: 2,
                        startMessage: 3,
                        endMessage: 4,
                        title: "Previous projection",
                        content: "The original messages do not use these positions anymore.",
                    },
                ]);
                db.prepare(
                    "UPDATE compartments SET rebase_status = 'unresolved' WHERE session_id = ? AND sequence = 2",
                ).run(sessionId);
            }
            insertTag(db, sessionId, "live-2:p0", "message", 50, 1);
            markTagDropped(db, sessionId, 1);
            const expand = createCtxExpandTools({ db }).ctx_expand;
            await check(async (start, end, verbose) =>
                String(
                    await expand.execute({ start, end, verbose }, {
                        sessionID: sessionId,
                    } as never),
                ),
            );
        } finally {
            unregister();
            closeQuietly(db);
        }
    }

    it("reads a dropped live-tail range in transcript and verbose modes", async () => {
        await withRangeFixture(true, async (read) => {
            for (const verbose of [false, true])
                expect(await read(2, 2, verbose)).toContain("dropped raw text");
        });
    });

    it("refuses a fully present live-tail range with the existing explanation", async () => {
        await withRangeFixture(true, async (read) => {
            expect(await read(3, 3)).toBe(
                "Range 3-3 is entirely within the live tail (after the last compacted message 1); those messages are already visible in context.",
            );
        });
    });

    it("uses the existing contiguous renderer for a mixed live-tail range", async () => {
        await withRangeFixture(true, async (read) => {
            for (const verbose of [false, true]) {
                const text = await read(2, 3, verbose);
                expect(text).toContain("dropped raw text");
                expect(text).toContain("present raw text");
            }
        });
    });

    it("does not clamp or refuse ranges without a summary", async () => {
        await withRangeFixture(false, async (read) => {
            expect(await read(3, 3)).toContain("present raw text");
            expect(await read(2, 3)).toContain("dropped raw text");
        });
    });

    it("refuses a dropped live-tail range touching an unresolved compartment's old coordinates", async () => {
        await withRangeFixture(
            true,
            async (read) => {
                expect(await read(2, 2)).toContain("dropped raw text");
                for (const verbose of [false, true]) {
                    expect(await read(2, 3, verbose)).toBe(
                        "Range 2-3 is entirely within the live tail (after the last compacted message 1); those messages are already visible in context.",
                    );
                }
            },
            true,
        );
    });

    it("keeps the historical clamp when a straddling range touches unresolved coordinates", async () => {
        await withRangeFixture(
            true,
            async (read) => {
                const text = await read(1, 3);
                expect(text).toContain("earlier raw text");
                expect(text).not.toContain("dropped raw text");
                expect(text).not.toContain("present raw text");
            },
            true,
        );
    });

    it("keeps the historical unclamped read when every compartment is unresolved", async () => {
        await withRangeFixture(
            false,
            async (read) => {
                const text = await read(2, 3);
                expect(text).toContain("dropped raw text");
                expect(text).toContain("present raw text");
            },
            true,
        );
    });
});
