import { afterEach, beforeEach, describe, expect, it, spyOn } from "bun:test";
import { writeFileSync } from "node:fs";
import { join } from "node:path";
import {
    appendCompartments,
    getCompartments,
    getRecompPartialRange,
} from "../../features/magic-context/compartment-storage";
import { initializeDatabase } from "../../features/magic-context/storage-db";
import { _resetHarnessForTesting, setHarness } from "../../shared/harness";
import { Database } from "../../shared/sqlite";
import { createTestTempDir } from "../../shared/test-temp-dir";
import { executeContextRecompWithResult } from "./compartment-runner";
import type { HiddenCompletionExecutor } from "./compartment-runner-types";
import { setRawMessageProvider } from "./read-session-chunk";
import type { RawMessage } from "./read-session-raw";

const sessionId = "ses-verified-recomp-prefix";
const allPassStarts = [1, 3, 5, 7, 9, 11];
const unchanged =
    "## Magic Recomp — Deferred\n\nRaw history changed while the historian was running. Your current history is unchanged. Run /ctx-recomp again to read the current messages.";
const keptSix =
    "## Magic Recomp — Deferred\n\nRaw history changed while the historian was running. Kept 6 rebuilt summaries staged; your current history is unchanged, and running /ctx-recomp again with the same arguments continues from there.";

function staged(db: Database) {
    return db
        .prepare<[string], { id: number; sequence: number; end_message: number }>(
            "SELECT * FROM recomp_compartments WHERE session_id = ? ORDER BY sequence",
        )
        .all(sessionId);
}

function stagedFacts(db: Database) {
    return db.prepare("SELECT * FROM recomp_facts WHERE session_id = ?").all(sessionId);
}

function live(db: Database) {
    return getCompartments(db, sessionId).map(({ id: _id, createdAt: _createdAt, ...row }) => row);
}

function seedLive(db: Database, ranges: [number, number][]) {
    appendCompartments(
        db,
        sessionId,
        ranges.map(([startMessage, endMessage], sequence) => ({
            sequence,
            startMessage,
            endMessage,
            startMessageId: `m${startMessage}`,
            endMessageId: `m${endMessage}`,
            title: "Original",
            content: "Published before the rebuild",
        })),
    );
}

function fixture(textFor = (ordinal: number) => `Original text for message ${ordinal}`) {
    const raw: RawMessage[] = Array.from({ length: 17 }, (_, i) => ({
        id: `m${i + 1}`,
        ordinal: i + 1,
        role: "user",
        parts: [{ type: "text", text: textFor(i + 1) }],
    }));
    let beforeCheck: (() => void) | undefined;
    const unregister = setRawMessageProvider(sessionId, {
        readMessages: () => raw,
        iterateMessageRange: (start, end) => raw.slice(start - 1, end),
        readMessagePage: (after, limit, end) => {
            const hook = beforeCheck;
            beforeCheck = undefined;
            hook?.();
            return raw.slice(after, Math.min(end, after + limit));
        },
    });
    const edit = (ordinal: number) => {
        raw[ordinal - 1].parts = [{ type: "text", text: `Changed text for message ${ordinal}` }];
    };
    const remove = (ordinal: number) => {
        raw.splice(ordinal - 1, 1);
        raw.forEach((message, index) => {
            message.ordinal = index + 1;
        });
    };
    async function run(
        db: Database,
        {
            range,
            onCheck,
            stopAt,
        }: { range?: { start: number; end: number }; onCheck?: () => void; stopAt?: number } = {},
    ) {
        const starts: number[] = [];
        const prompts: string[] = [];
        let prompt = "";
        const executor: HiddenCompletionExecutor = {
            capabilities: { tools: false, harness: "opencode" },
            open: async () => ({ id: "mock-historian", childSessionId: "mock-historian" }),
            attempt: async (_handle, request) => {
                prompt = JSON.stringify(request);
            },
            collect: async () => {
                const match = prompt.match(/Messages (\d+)-(\d+):/);
                if (!match) throw new Error("historian did not receive a raw range");
                const start = Number(match[1]);
                const end = Math.min(Number(match[2]), start + 1);
                starts.push(start);
                prompts.push(prompt);
                if (start !== stopAt && (end === (range?.end ?? 12) || end + 1 === stopAt)) {
                    beforeCheck = onCheck;
                }
                const compartments = Array.from({ length: end - start + 1 }, (_, index) => {
                    const n = start + index;
                    const text = prompt.includes(`Changed text for message ${n}`) ? "new" : "old";
                    return `<compartment start="${n}" end="${n}" title="Summary ${n}"><p1>${text} summary for ${n}.</p1></compartment>`;
                }).join("");
                return {
                    text:
                        start === stopAt
                            ? "Invalid history response"
                            : `<output>${compartments}<unprocessed_from>${end + 1}</unprocessed_from><facts><ARCHITECTURE>* Fact from pass starting ${start}.</ARCHITECTURE></facts></output>`,
                    reasoning: null,
                    lengthCapped: false,
                    usage: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
                };
            },
            close: async () => {},
        };
        try {
            const result = await executeContextRecompWithResult(
                {
                    db,
                    sessionId,
                    hiddenCompletionExecutor: executor,
                    directory: process.cwd(),
                    historianChunkTokens: 10_000,
                    historianTimeoutMs: 1_000,
                },
                { range },
            );
            return { ...result, starts, prompts };
        } finally {
            beforeCheck = undefined;
        }
    }
    return { run, edit, remove, unregister };
}

function memoryDb() {
    const db = new Database(":memory:");
    initializeDatabase(db);
    return db;
}

describe("verified rebuild prefix", () => {
    beforeEach(() => setHarness("opencode2"));
    afterEach(() => _resetHarnessForTesting());

    it("keeps exactly three whole passes when pass four's covered lookahead changes and resumes with the same prompt", async () => {
        const source = fixture();
        const db = memoryDb();
        const uninterruptedDb = memoryDb();
        try {
            seedLive(db, [[1, 12]]);
            const original = getCompartments(db, sessionId);
            let before: ReturnType<typeof staged> = [];
            let factsBefore: unknown[] = [];
            const first = await source.run(db, {
                onCheck: () => {
                    before = staged(db);
                    factsBefore = stagedFacts(db);
                    source.edit(7);
                },
            });
            expect(first.starts).toEqual(allPassStarts);
            expect(first.prompts[2]).toContain("Original text for message 7");
            expect(first).toMatchObject({ published: false, message: keptSix });
            expect(getCompartments(db, sessionId)).toEqual(original);
            expect(before).toHaveLength(12);
            expect(staged(db)).toEqual(before.slice(0, 6));
            expect(factsBefore).toHaveLength(1);
            expect(stagedFacts(db)).toEqual([]);

            const resumed = await source.run(db);
            expect(resumed.starts).toEqual([7, 9, 11]);
            expect(resumed.message).toContain("across 6 historian passes");
            expect(resumed.published).toBe(true);
            const uninterrupted = await source.run(uninterruptedDb);
            expect(uninterrupted.starts).toEqual(allPassStarts);
            expect(resumed.prompts[0]).toEqual(uninterrupted.prompts[3]);
            expect(live(db)).toEqual(live(uninterruptedDb));
        } finally {
            source.unregister();
            db.close();
            uninterruptedDb.close();
        }
    });

    it("retains the old reply and clears the whole stage when the first pass changes", async () => {
        const source = fixture();
        const db = memoryDb();
        try {
            seedLive(db, [[1, 12]]);
            const original = getCompartments(db, sessionId);
            const result = await source.run(db, { onCheck: () => source.edit(1) });
            expect(result).toMatchObject({ published: false, message: unchanged });
            expect(getCompartments(db, sessionId)).toEqual(original);
            expect(staged(db)).toEqual([]);
            expect(stagedFacts(db)).toEqual([]);
            expect(getRecompPartialRange(db, sessionId)).toBeNull();
        } finally {
            source.unregister();
            db.close();
        }
    });

    it("rechecks the kept digests and counts a kept-prefix conflict toward the third-conflict pause", async () => {
        const source = fixture();
        const db = memoryDb();
        try {
            expect((await source.run(db, { onCheck: () => source.edit(7) })).message).toBe(keptSix);
            const second = await source.run(db, { onCheck: () => source.edit(5) });
            expect(second.starts).toEqual([7, 9, 11]);
            expect(second.message).toContain("Kept 4 rebuilt summaries");
            const third = await source.run(db, { onCheck: () => source.edit(3) });
            expect(third.starts).toEqual([5, 7, 9, 11]);
            expect(third.message).toStartWith("## Magic Recomp — Failed");
            expect(third.message).toContain("Kept 2 rebuilt summaries");
            expect(staged(db).map((row) => row.end_message)).toEqual([1, 2]);
        } finally {
            source.unregister();
            db.close();
        }
    });

    it("keeps the range marker and only reruns the cut suffix inside the range", async () => {
        const source = fixture();
        const db = memoryDb();
        const range = { start: 3, end: 12 };
        try {
            seedLive(db, [
                [1, 2],
                [3, 12],
                [13, 14],
            ]);
            let before: ReturnType<typeof staged> = [];
            let marker: ReturnType<typeof getRecompPartialRange>;
            const result = await source.run(db, {
                range,
                onCheck: () => {
                    before = staged(db);
                    marker = getRecompPartialRange(db, sessionId);
                    db.prepare(
                        "INSERT INTO recomp_facts (session_id, category, content, pass_number, created_at) VALUES (?, 'ARCHITECTURE', 'Stale fact', 5, 0)",
                    ).run(sessionId);
                    source.edit(9);
                },
            });
            expect(result.starts).toEqual([3, 5, 7, 9, 11]);
            expect(result).toMatchObject({ published: false, message: keptSix });
            expect(staged(db)).toEqual(before.slice(0, 7));
            expect(stagedFacts(db)).toEqual([]);
            expect(getRecompPartialRange(db, sessionId)).toEqual(marker!);
            expect(marker!).toEqual(range);
            const resumed = await source.run(db, { range });
            expect(resumed.starts).toEqual([9, 11]);
            expect(resumed.message).toContain("using 5 historian passes");
            expect(resumed.published).toBe(true);
            expect(getCompartments(db, sessionId).map((row) => row.endMessage)).toEqual([
                2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 14,
            ]);
        } finally {
            source.unregister();
            db.close();
        }
    });

    it("cuts at the first shifted ID in pass three, including every later pass", async () => {
        const source = fixture((ordinal) =>
            ordinal >= 5 && ordinal <= 7
                ? "Identical text"
                : `Original text for message ${ordinal}`,
        );
        const db = memoryDb();
        try {
            const result = await source.run(db, { onCheck: () => source.remove(5) });
            expect(result).toMatchObject({ published: false });
            expect(result.message).toContain("Kept 4 rebuilt summaries");
            expect(staged(db).map((row) => row.end_message)).toEqual([1, 2, 3, 4]);
            expect(live(db)).toEqual([]);
        } finally {
            source.unregister();
            db.close();
        }
    });

    it("leaves staging and published history intact if the lease is lost after the check", async () => {
        const source = fixture();
        const db = memoryDb();
        try {
            seedLive(db, [[1, 12]]);
            const original = getCompartments(db, sessionId);
            let before: ReturnType<typeof staged> = [];
            let factsBefore: unknown[] = [];
            const result = await source.run(db, {
                onCheck: () => {
                    before = staged(db);
                    factsBefore = stagedFacts(db);
                    source.edit(7);
                    const transaction = db.transaction.bind(db);
                    const intercept = spyOn(db, "transaction").mockImplementation((callback) => {
                        intercept.mockRestore();
                        db.prepare(
                            "UPDATE compartment_state_lease SET holder_id = 'new-owner' WHERE session_id = ?",
                        ).run(sessionId);
                        return transaction(callback);
                    });
                },
            });
            expect(result).toMatchObject({
                published: false,
                message:
                    "## Magic Recomp — Skipped\n\nThe rebuild no longer holds its publication lease. No history was replaced.",
            });
            expect(before).toHaveLength(12);
            expect(staged(db)).toEqual(before);
            expect(stagedFacts(db)).toEqual(factsBefore);
            expect(getCompartments(db, sessionId)).toEqual(original);
        } finally {
            source.unregister();
            db.close();
        }
    });

    it("cuts instead of publishing when a stopped rebuild would publish a partial result", async () => {
        const source = fixture();
        const db = memoryDb();
        try {
            const result = await source.run(db, { stopAt: 9, onCheck: () => source.edit(5) });
            expect(result.starts).toContain(9);
            expect(result).toMatchObject({ published: false });
            expect(result.message).toContain("Kept 4 rebuilt summaries");
            expect(staged(db).map((row) => row.end_message)).toEqual([1, 2, 3, 4]);
            expect(live(db)).toEqual([]);
        } finally {
            source.unregister();
            db.close();
        }
    });

    it("clears everything on conflict when pre-restart passes have no digest record", async () => {
        const source = fixture();
        const { dir, cleanup } = createTestTempDir("recomp-restart-");
        const path = join(dir, "context.db");
        let db = new Database(path);
        try {
            initializeDatabase(db);
            seedLive(db, [[1, 12]]);
            const paused = await source.run(db, { stopAt: 5 });
            expect(paused.message).toStartWith("## Magic Recomp — Paused");
            expect(staged(db)).toHaveLength(4);
            db.close();
            db = new Database(path);
            const result = await source.run(db, { onCheck: () => source.edit(9) });
            expect(result.starts).toEqual([5, 7, 9, 11]);
            expect(result).toMatchObject({ published: false, message: unchanged });
            expect(staged(db)).toEqual([]);
            expect(stagedFacts(db)).toEqual([]);
            expect(getCompartments(db, sessionId)).toHaveLength(1);
        } finally {
            source.unregister();
            db.close();
            cleanup();
        }
    });

    it("completes from the retained rows after restart using the stored pass count", async () => {
        const source = fixture();
        const { dir, cleanup } = createTestTempDir("recomp-cut-restart-");
        const path = join(dir, "context.db");
        let db = new Database(path);
        try {
            initializeDatabase(db);
            expect((await source.run(db, { onCheck: () => source.edit(7) })).message).toBe(keptSix);
            db.close();
            db = new Database(path);
            const resumed = await source.run(db);
            expect(resumed.starts).toEqual([7, 9, 11]);
            expect(resumed.message).toContain("across 9 historian passes");
            expect(resumed.published).toBe(true);
            expect(getCompartments(db, sessionId)).toHaveLength(12);
        } finally {
            source.unregister();
            db.close();
            cleanup();
        }
    });

    it("records statements and replies for unchanged full, range, and stopped rebuilds", async () => {
        const source = fixture();
        const dbs = [memoryDb(), memoryDb(), memoryDb()];
        try {
            const transcripts = [];
            for (const [index, db] of dbs.entries()) {
                const range = index === 1 ? { start: 3, end: 12 } : undefined;
                const stopAt = index === 2 ? 9 : undefined;
                if (range)
                    seedLive(db, [
                        [1, 2],
                        [3, 12],
                        [13, 14],
                    ]);
                const statements: string[] = [];
                const exec = db.exec.bind(db);
                const prepare = db.prepare.bind(db);
                spyOn(db, "exec").mockImplementation((sql) => {
                    statements.push(`exec ${sql}`);
                    return exec(sql);
                });
                spyOn(db, "prepare").mockImplementation((sql) => {
                    const statement = prepare(sql);
                    return new Proxy(statement, {
                        get(target, key) {
                            const method = Reflect.get(target, key, target);
                            if (typeof method !== "function") return method;
                            if (
                                key !== "run" &&
                                key !== "all" &&
                                key !== "get" &&
                                key !== "iterate"
                            )
                                return method.bind(target);
                            return (...args: unknown[]) => {
                                statements.push(`${key} ${sql}`);
                                return method.apply(target, args);
                            };
                        },
                    });
                });
                const { message, published } = await source.run(db, { range, stopAt });
                expect(published).toBe(true);
                expect(statements.some((sql) => sql.includes("DELETE FROM compartments"))).toBe(
                    true,
                );
                transcripts.push({ range, stopAt, statements, message });
            }
            if (process.env.MC_RECOMP_TRACE_REPORT) {
                writeFileSync(
                    process.env.MC_RECOMP_TRACE_REPORT,
                    JSON.stringify(transcripts, null, 2),
                );
            }
        } finally {
            source.unregister();
            for (const db of dbs) db.close();
        }
    });
});
