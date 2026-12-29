import { afterEach, describe, expect, mock, spyOn, test } from "bun:test";

import { DREAMER_REVIEWER_AGENT } from "../../../agents/dreamer";
import type { HiddenCompletionExecutor } from "../../../hooks/magic-context/compartment-runner-types";
import { _resetKeepSubagentsForTesting, setKeepSubagents } from "../../../shared/keep-subagents";
import * as logger from "../../../shared/logger";
import { Database } from "../../../shared/sqlite";
import { acquireLease } from "../dreamer/lease";
import { runMigrations } from "../migrations";
import { initializeDatabase } from "../storage-db";
import { reviewUserMemories } from "./review-user-memories";
import {
    deleteUserMemoryCandidates,
    dismissUserMemory,
    getActiveUserMemories,
    getUserMemoryCandidates,
    insertUserMemory,
    insertUserMemoryCandidates,
    updateUserMemoryContent,
} from "./storage-user-memory";

function freshDb(leaseKey: string): Database {
    const db = new Database(":memory:");
    initializeDatabase(db);
    runMigrations(db);
    expect(acquireLease(db, "holder", leaseKey)).toBe(true);
    return db;
}

afterEach(() => {
    _resetKeepSubagentsForTesting();
    mock.restore();
});

describe("reviewUserMemories", () => {
    for (const transport of ["child session", "completion carrier"] as const) {
        test(`uses only observations shown to the ${transport} reviewer and counts rows written`, async () => {
            const leaseKey = "review-snapshot";
            const db = freshDb(leaseKey);
            try {
                insertUserMemoryCandidates(db, [
                    { sessionId: "s1", content: "Prefers short replies." },
                    { sessionId: "s2", content: "Checks diffs." },
                    { sessionId: "s3", content: "Expects tests." },
                    { sessionId: "s4", content: "Reads test logs." },
                    { sessionId: "s5", content: "Keep for later." },
                ]);
                const existing = insertUserMemory(db, "Checks code.", []);
                const missing = insertUserMemory(db, "A memory removed during review.", []);
                const dismiss = insertUserMemory(db, "An obsolete stable memory.", []);
                const offered = getUserMemoryCandidates(db);
                const [promoted, updated, consumed, removed, keep] = offered.map(({ id }) => id);
                const lateContents = ["Late explicit", "Late promotion", "Late update"];
                let answer = "";
                const respond = (prompt: string) => {
                    for (const candidate of offered) expect(prompt).toContain(candidate.content);
                    for (const content of lateContents) expect(prompt).not.toContain(content);
                    deleteUserMemoryCandidates(db, [removed]);
                    db.prepare("DELETE FROM user_memories WHERE id = ?").run(missing);
                    insertUserMemoryCandidates(
                        db,
                        lateContents.map((content) => ({ sessionId: "late", content })),
                    );
                    const lateIds = new Map(
                        getUserMemoryCandidates(db).map(({ content, id }) => [content, id]),
                    );
                    const lateStable = insertUserMemory(db, "New stable memory.", []);
                    answer = JSON.stringify({
                        promote: [
                            {
                                content: "Prefers concise replies.",
                                candidate_ids: [promoted, lateIds.get("Late promotion")],
                            },
                        ],
                        update_existing: [
                            {
                                memory_id: existing,
                                content: "Checks diffs carefully.",
                                candidate_ids: [updated, lateIds.get("Late update")],
                            },
                            {
                                memory_id: lateStable,
                                content: "Wrong target.",
                                candidate_ids: [keep],
                            },
                            { memory_id: missing, content: "This row is gone." },
                        ],
                        dismiss_existing: [
                            { memory_id: lateStable },
                            { memory_id: missing },
                            { memory_id: dismiss },
                        ],
                        consume_candidate_ids: [consumed, removed, lateIds.get("Late explicit")],
                    });
                };
                const client = {
                    session: {
                        create: async () => ({ id: "review" }),
                        prompt: async ({ body }: { body: { parts: { text: string }[] } }) => {
                            respond(body.parts[0].text);
                            return {};
                        },
                        messages: async () => ({
                            data: [
                                {
                                    info: { role: "assistant", time: { created: 1 } },
                                    parts: [{ type: "text", text: answer }],
                                },
                            ],
                        }),
                        delete: async () => ({}),
                    },
                };
                const hiddenCompletionExecutor = {
                    capabilities: { tools: false, harness: "opencode2" },
                    open: async () => ({ id: "review" }),
                    attempt: async (_handle, request) =>
                        respond(request.body?.parts?.[0]?.text ?? ""),
                    collect: async () => ({ text: answer, reasoning: null, lengthCapped: false }),
                    close: async () => {},
                } satisfies HiddenCompletionExecutor;
                const result = await reviewUserMemories({
                    db,
                    ...(transport === "child session"
                        ? { client: client as never }
                        : { hiddenCompletionExecutor }),
                    parentSessionId: "ses-parent",
                    sessionDirectory: "/repo/project",
                    holderId: "holder",
                    leaseKey,
                    deadline: Date.now() + 60_000,
                    promotionThreshold: 3,
                });

                expect(
                    getUserMemoryCandidates(db)
                        .map(({ content }) => content)
                        .sort(),
                ).toEqual(["Keep for later.", ...lateContents]);
                const active = getActiveUserMemories(db);
                expect(
                    active.find(({ content }) => content === "Prefers concise replies.")
                        ?.sourceCandidateIds,
                ).toEqual([promoted]);
                expect(active.map(({ content }) => content).sort()).toEqual([
                    "Checks diffs carefully.",
                    "New stable memory.",
                    "Prefers concise replies.",
                ]);
                expect(result).toEqual({
                    promoted: 1,
                    merged: 1,
                    dismissed: 1,
                    candidatesConsumed: 3,
                });
            } finally {
                db.close();
            }
        });
    }

    test("leaves a line alone that the person changed while the reviewer was answering", async () => {
        const leaseKey = "review-edited-line";
        const db = freshDb(leaseKey);
        try {
            insertUserMemoryCandidates(db, [
                { sessionId: "s1", content: "Wants short answers." },
                { sessionId: "s2", content: "Checks diffs." },
                { sessionId: "s3", content: "Reads test logs." },
            ]);
            const [forEdited, forPlain, explicit] = getUserMemoryCandidates(db).map(({ id }) => id);
            const edited = insertUserMemory(db, "Likes long answers.", []);
            const obsolete = insertUserMemory(db, "Uses an old editor.", []);
            const removed = insertUserMemory(db, "Works at night.", []);
            const plain = insertUserMemory(db, "Checks code.", []);
            const removedBefore = insertUserMemory(db, "Uses two screens.", []);
            dismissUserMemory(db, removedBefore);
            const hiddenCompletionExecutor = {
                capabilities: { tools: false, harness: "opencode2" },
                open: async () => ({ id: "review" }),
                attempt: async () => {
                    updateUserMemoryContent(db, edited, "Likes long answers about design only.");
                    updateUserMemoryContent(db, obsolete, "Uses a new editor.");
                    dismissUserMemory(db, removed);
                },
                collect: async () => ({
                    text: JSON.stringify({
                        update_existing: [
                            {
                                memory_id: edited,
                                content: "Likes short answers.",
                                candidate_ids: [forEdited],
                            },
                            { memory_id: removed, content: "Works in the morning." },
                            { memory_id: removedBefore, content: "Uses three screens." },
                            {
                                memory_id: plain,
                                content: "Checks diffs carefully.",
                                candidate_ids: [forPlain],
                            },
                        ],
                        dismiss_existing: [{ memory_id: obsolete }],
                        consume_candidate_ids: [forEdited, explicit],
                    }),
                    reasoning: null,
                    lengthCapped: false,
                }),
                close: async () => {},
            } satisfies HiddenCompletionExecutor;

            const result = await reviewUserMemories({
                db,
                hiddenCompletionExecutor,
                parentSessionId: "ses-parent",
                sessionDirectory: "/repo/project",
                holderId: "holder",
                leaseKey,
                deadline: Date.now() + 60_000,
                promotionThreshold: 3,
            });

            expect(result).toEqual({ promoted: 0, merged: 1, dismissed: 0, candidatesConsumed: 2 });
            expect(
                db.prepare("SELECT content, status FROM user_memories ORDER BY id").all(),
            ).toEqual([
                { content: "Likes long answers about design only.", status: "active" },
                { content: "Uses a new editor.", status: "active" },
                { content: "Works at night.", status: "dismissed" },
                { content: "Checks diffs carefully.", status: "active" },
                { content: "Uses two screens.", status: "dismissed" },
            ]);
            // The observation behind the merge that was left out waits for the next review.
            expect(getUserMemoryCandidates(db).map(({ id }) => id)).toEqual([forEdited]);
        } finally {
            db.close();
        }
    });

    test("archives but does not delete an unsettled child and logs its sweep handoff", async () => {
        const db = freshDb("review-user-memories");
        insertUserMemoryCandidates(db, [
            { content: "User prefers concise updates", sessionId: "s1" },
        ]);
        const deleted: string[] = [];
        const archived: unknown[] = [];
        const logSpy = spyOn(logger, "log").mockImplementation(() => {});
        const prompt = mock(async () => {
            throw new Error("model unavailable");
        });
        const client = {
            session: {
                create: mock(async () => ({ id: "child-user-memories" })),
                prompt,
                update: mock(async (input: unknown) => {
                    archived.push(input);
                    return {};
                }),
                delete: mock(async ({ path }: { path: { id: string } }) => {
                    deleted.push(path.id);
                    return {};
                }),
            },
        } as never;

        await expect(
            reviewUserMemories({
                db,
                client,
                parentSessionId: "ses-parent",
                sessionDirectory: "/repo/project",
                holderId: "holder",
                leaseKey: "review-user-memories",
                deadline: Date.now() + 60_000,
                promotionThreshold: 1,
            }),
        ).rejects.toThrow("model unavailable");

        expect(
            prompt.mock.calls.some(([input]) => {
                const body = (input as { body?: { agent?: string } }).body;
                return body?.agent === DREAMER_REVIEWER_AGENT;
            }),
        ).toBe(true);
        const reviewerRequest = prompt.mock.calls.find(([input]) => {
            const body = (input as { body?: { agent?: string } }).body;
            return body?.agent === DREAMER_REVIEWER_AGENT;
        })?.[0] as {
            body?: { system?: string; parts?: Array<{ text?: string }> };
        };
        expect(reviewerRequest.body?.system).toContain("verb-first statements without a subject");
        expect(reviewerRequest.body?.parts?.[0]?.text).toContain(
            "verb-first statement without a subject",
        );
        expect(deleted).toEqual([]);
        expect(archived).toEqual([
            {
                path: { id: "child-user-memories" },
                query: { directory: "/repo/project" },
                body: { time: { archived: expect.any(Number) } },
            },
        ]);
        expect(
            logSpy.mock.calls.some(
                ([message]) =>
                    message ===
                    "[dreamer] user-memories: prompt unsettled — session child-user-memories left to the age-gated sweep",
            ),
        ).toBe(true);
        db.close();
    });

    test("keeps a settled privacy child because keep_subagents covers the privacy class", async () => {
        setKeepSubagents(true);
        const db = freshDb("review-user-memories-settled");
        insertUserMemoryCandidates(db, [
            { content: "User prefers concise updates", sessionId: "s1" },
        ]);
        const deleted: string[] = [];
        const client = {
            session: {
                create: mock(async () => ({ id: "settled-user-memories" })),
                prompt: mock(async () => ({})),
                messages: mock(async () => ({
                    data: [
                        {
                            info: { role: "assistant", time: { created: Date.now() } },
                            parts: [
                                {
                                    type: "text",
                                    text: '{"promote":[],"update_existing":[],"dismiss_existing":[],"consume_candidate_ids":[1]}',
                                },
                            ],
                        },
                    ],
                })),
                update: mock(async () => ({})),
                delete: mock(async ({ path }: { path: { id: string } }) => {
                    deleted.push(path.id);
                    return {};
                }),
            },
        };

        await reviewUserMemories({
            db,
            client: client as never,
            parentSessionId: "ses-parent",
            sessionDirectory: "/repo/project",
            holderId: "holder",
            leaseKey: "review-user-memories-settled",
            deadline: Date.now() + 60_000,
            promotionThreshold: 1,
        });

        expect(deleted).toEqual([]);
        expect(client.session.update).not.toHaveBeenCalled();
        db.close();
    });

    test("consumes promoted and merged candidates even when the verdict omits them from consume_candidate_ids", async () => {
        const db = freshDb("review-user-memories-consume");
        insertUserMemoryCandidates(db, [
            { content: "User prefers concise updates", sessionId: "s1" },
            { content: "User likes short answers", sessionId: "s2" },
            { content: "User reviews diffs line by line", sessionId: "s3" },
            { content: "Unrelated one-off mood", sessionId: "s4" },
        ]);
        const existing = insertUserMemory(db, "User reviews code carefully", []);
        const verdict = {
            promote: [{ content: "User prefers concise answers", candidate_ids: [1, 2] }],
            update_existing: [
                {
                    memory_id: existing,
                    content: "User reviews diffs line by line",
                    candidate_ids: [3],
                },
            ],
            dismiss_existing: [],
            consume_candidate_ids: [],
        };
        const client = {
            session: {
                create: mock(async () => ({ id: "consume-user-memories" })),
                prompt: mock(async () => ({})),
                messages: mock(async () => ({
                    data: [
                        {
                            info: { role: "assistant", time: { created: Date.now() } },
                            parts: [{ type: "text", text: JSON.stringify(verdict) }],
                        },
                    ],
                })),
                update: mock(async () => ({})),
                delete: mock(async () => ({})),
            },
        };

        await reviewUserMemories({
            db,
            client: client as never,
            parentSessionId: "ses-parent",
            sessionDirectory: "/repo/project",
            holderId: "holder",
            leaseKey: "review-user-memories-consume",
            deadline: Date.now() + 60_000,
            promotionThreshold: 1,
        });

        // A promoted candidate left in the pool would be promoted again by the
        // next review, duplicating the stable memory.
        expect(getUserMemoryCandidates(db).map((candidate) => candidate.content)).toEqual([
            "Unrelated one-off mood",
        ]);
        db.close();
    });
});
