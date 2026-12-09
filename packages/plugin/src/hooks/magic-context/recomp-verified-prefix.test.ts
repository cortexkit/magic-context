import { afterEach, beforeEach, describe, expect, it, spyOn } from "bun:test";
import { writeFileSync } from "node:fs";
import { join } from "node:path";
import { acquireCompartmentLease } from "../../features/magic-context/compartment-lease";
import {
    appendCompartments,
    getCompartments,
    getRecompPartialRange,
    getRecompStaging,
    saveRecompStagingPass,
} from "../../features/magic-context/compartment-storage";
import { initializeDatabase } from "../../features/magic-context/storage-db";
import { _resetHarnessForTesting, setHarness } from "../../shared/harness";
import { Database } from "../../shared/sqlite";
import { createTestTempDir } from "../../shared/test-temp-dir";
import { executeContextRecompWithResult } from "./compartment-runner";
import type { HiddenCompletionExecutor } from "./compartment-runner-types";
import {
    discardStaleRecompInput,
    loadStagedHistorianInput,
    rememberStagedHistorianInput,
    retainStagedHistorianPass,
    stagedPassAtMismatch,
} from "./historian-publication-input";
import { readSessionChunk, setRawMessageProvider } from "./read-session-chunk";
import type { RawMessage } from "./read-session-raw";

const sessionId = "ses-verified-recomp-prefix";
const allPassStarts = [1, 3, 5, 7, 9, 11];
const unchanged =
    "## Magic Recomp — Deferred\n\nRaw history changed while the historian was running. Your current history is unchanged. Run /ctx-recomp again to read the current messages.";
const keptSix =
    "## Magic Recomp — Deferred\n\nRaw history changed while the historian was running. Kept 6 rebuilt summaries staged; your current history is unchanged, and running /ctx-recomp again with the same arguments continues from there.";
const markerCategory = "__mc_recomp_verified_prefix";
const padding = " payload".repeat(240);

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

function fixture(
    textFor = (ordinal: number) => `Original text for message ${ordinal}`,
    readLength = 2,
) {
    const raw: RawMessage[] = Array.from({ length: 17 }, (_, i) => ({
        id: `m${i + 1}`,
        ordinal: i + 1,
        role: readLength && i < 12 && i % 2 ? "assistant" : "user",
        parts: [{ type: "text", text: textFor(i + 1) + (readLength ? padding : "") }],
    }));
    let beforeCheck: (() => void) | undefined;
    function checkHook() {
        const hook = beforeCheck;
        beforeCheck = undefined;
        hook?.();
    }
    const unregister = setRawMessageProvider(sessionId, {
        readMessages: () => raw,
        iterateMessageRange: (start, end) => raw.slice(start - 1, end),
        readMessagePage: (after, limit, end) => {
            checkHook();
            return raw.slice(after, Math.min(end, after + limit));
        },
    });
    const edit = (ordinal: number) => {
        raw[ordinal - 1].parts = [
            {
                type: "text",
                text: `Changed text for message ${ordinal}` + (readLength ? padding : ""),
            },
        ];
    };
    const remove = (ordinal: number) => {
        raw.splice(ordinal - 1, 1);
        raw.forEach((message, index) => {
            message.ordinal = index + 1;
        });
    };
    const silenceRemaining = (after: number) => {
        for (const message of raw.slice(after, 12)) message.parts = [];
    };
    async function run(
        db: Database,
        {
            range,
            onCheck,
            stopAt,
            windows,
        }: {
            range?: { start: number; end: number };
            onCheck?: () => void;
            stopAt?: number;
            windows?: boolean;
        } = {},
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
                const saw = [...prompt.matchAll(/Changed text for message (\d+)/g)].map((change) =>
                    Number(change[1]),
                );
                const compartments = Array.from({ length: end - start + 1 }, (_, index) => {
                    const n = start + index;
                    const text = saw.includes(n) ? "new" : "old";
                    return `<compartment start="${n}" end="${n}" title="Summary ${n}"><p1>${text} summary for ${n}; prompt saw edits at [${saw.join(",")}].</p1></compartment>`;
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
                    historianChunkTokens: readLength ? readLength * 240 + 80 : 10_000,
                    historianTimeoutMs: 1_000,
                    ...(windows
                        ? {
                              readRecompPublicationInput: (from, to) => {
                                  checkHook();
                                  return raw.slice(from - 1, to);
                              },
                          }
                        : {}),
                },
                { range },
            );
            return { ...result, starts, prompts };
        } finally {
            beforeCheck = undefined;
        }
    }
    return { run, edit, remove, silenceRemaining, unregister };
}

function memoryDb() {
    const db = new Database(":memory:");
    initializeDatabase(db);
    return db;
}

function stagedInputFixture(db: Database, missingOrdinal?: number) {
    const holder = "prefix-test-holder";
    if (!acquireCompartmentLease(db, sessionId, holder)) throw new Error("lease fixture failed");
    const input = loadStagedHistorianInput(db, sessionId, false);
    const compartments = [1, 3, 5].map((start, sequence) => {
        const row = {
            sequence,
            startMessage: start,
            endMessage: start + 1,
            startMessageId: `m${start}`,
            endMessageId: `m${start + 1}`,
            title: "Staged",
            content: `Staged ${start}`,
        };
        const chunk = readSessionChunk(sessionId, 560, start, 13, { captureInputDigests: true });
        const digests = new Map(chunk.inputDigests);
        if (missingOrdinal !== undefined) digests.delete(missingOrdinal);
        retainStagedHistorianPass(input, sequence + 1, { ...chunk, inputDigests: digests }, [row]);
        return row;
    });
    const write = () => saveRecompStagingPass(db, sessionId, 3, compartments, []);
    write();
    rememberStagedHistorianInput(db, sessionId, input);
    return {
        input,
        write,
        discard: (index: number) =>
            discardStaleRecompInput(db, sessionId, holder, () => false, input, index),
    };
}

describe("verified rebuild prefix", () => {
    beforeEach(() => setHarness("opencode2"));
    afterEach(() => _resetHarnessForTesting());

    it("keeps three whole passes when their prompts did not read the edited message", async () => {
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
            expect(first.prompts[2]).not.toContain("Original text for message 7");
            expect(first).toMatchObject({ published: false, message: keptSix });
            expect(getCompartments(db, sessionId)).toEqual(original);
            expect(before).toHaveLength(12);
            expect(staged(db)).toEqual(before.slice(0, 6));
            expect(factsBefore).toHaveLength(1);
            expect(stagedFacts(db)).toEqual([
                expect.objectContaining({ category: markerCategory, pass_number: 3 }),
            ]);

            const resumed = await source.run(db);
            expect(resumed.starts).toEqual([7, 9, 11]);
            expect(resumed.message).toContain("across 6 historian passes");
            expect(resumed.published).toBe(true);
            const uninterrupted = await source.run(uninterruptedDb);
            expect(uninterrupted.starts).toEqual(allPassStarts);
            expect(resumed.prompts[0]).toEqual(uninterrupted.prompts[3]);
            expect(live(db)).toEqual(live(uninterruptedDb));
            expect(stagedFacts(db)).toEqual([]);
            expect(resumed.prompts.join("\n")).not.toContain(markerCategory);
        } finally {
            source.unregister();
            db.close();
            uninterruptedDb.close();
        }
    });

    it("never keeps a pass missing a covered digest", () => {
        const source = fixture();
        const db = memoryDb();
        try {
            const { discard } = stagedInputFixture(db, 2);
            expect(discard(2)).toBe(unchanged);
            expect(staged(db)).toEqual([]);
        } finally {
            source.unregister();
            db.close();
        }
    });

    it.each([
        "rows",
        "record",
    ])("does not keep staging when its %s changed before the cut", (change) => {
        const source = fixture();
        const db = memoryDb();
        try {
            const { discard, write } = stagedInputFixture(db);
            if (change === "rows") write();
            else
                rememberStagedHistorianInput(
                    db,
                    sessionId,
                    loadStagedHistorianInput(db, sessionId, true),
                );
            expect(discard(2)).toBe(unchanged);
            expect(staged(db)).toEqual([]);
        } finally {
            source.unregister();
            db.close();
        }
    });

    it("charges a changed last input message to the pass that read it", () => {
        const source = fixture();
        const db = memoryDb();
        try {
            const { input, discard } = stagedInputFixture(db);
            source.edit(4);
            const cut = stagedPassAtMismatch(input, 4);
            expect(cut).toBe(1);
            expect(discard(cut)).toContain("Kept 1 rebuilt summary staged");
            expect(staged(db).map((row) => row.end_message)).toEqual([2]);
        } finally {
            source.unregister();
            db.close();
        }
    });

    it("cannot reuse a cut record captured in the other input form", async () => {
        const source = fixture();
        const db = memoryDb();
        try {
            expect(
                (await source.run(db, { windows: true, onCheck: () => source.edit(7) })).message,
            ).toBe(keptSix);
            source.edit(3);
            const resumed = await source.run(db);
            expect(resumed.starts).toEqual(allPassStarts);
            expect(resumed.published).toBe(true);
            expect(live(db)[2]?.p1).toContain("new summary for 3");
        } finally {
            source.unregister();
            db.close();
        }
    });

    it("checks only the kept record when a retry stops before rebuilding the cut suffix", async () => {
        const source = fixture();
        const db = memoryDb();
        try {
            expect((await source.run(db, { onCheck: () => source.edit(7) })).message).toBe(keptSix);
            source.remove(7);
            const resumed = await source.run(db, { stopAt: 7 });
            expect(resumed.starts[0]).toBe(7);
            expect(resumed.published).toBe(true);
            expect(live(db).map((row) => row.endMessage)).toEqual([1, 2, 3, 4, 5, 6]);
        } finally {
            source.unregister();
            db.close();
        }
    });

    it.each([
        false,
        true,
    ])("rechecks kept lookahead even if the retry stops before covering it (windows: %s)", async (windows) => {
        const source = fixture(undefined, 3);
        const db = memoryDb();
        try {
            const first = await source.run(db, { windows, onCheck: () => source.edit(7) });
            expect(first.message).toContain("Kept 4 rebuilt summaries");
            expect(first.prompts[1]).toContain("Original text for message 5");
            source.edit(5);
            const retry = await source.run(db, { windows, stopAt: 5 });
            expect(retry.starts[0]).toBe(5);
            expect(retry.published).toBe(false);
            expect(retry.message).toContain("Kept 2 rebuilt summaries");
            expect(staged(db).map((row) => row.end_message)).toEqual([1, 2]);
            expect(live(db)).toEqual([]);
        } finally {
            source.unregister();
            db.close();
        }
    });

    it("discards a kept prefix that immediately stops again and cannot carry the live tail", async () => {
        const source = fixture();
        const db = memoryDb();
        try {
            seedLive(db, [[1, 12]]);
            expect((await source.run(db, { onCheck: () => source.edit(7) })).message).toBe(keptSix);
            expect(staged(db)[0]).toMatchObject({ pass_number: 6 });
            expect(getRecompStaging(db, sessionId)?.passCount).toBe(3);
            source.silenceRemaining(6);
            const retry = await source.run(db);
            expect(retry.starts).toEqual([]);
            expect(retry.message).toContain("The unfinished rebuild was discarded.");
            expect(retry.published).toBe(false);
            expect(staged(db)).toEqual([]);
            expect(stagedFacts(db)).toEqual([]);
        } finally {
            source.unregister();
            db.close();
        }
    });

    describe.each(["digests", "windows"])("lookahead in %s", (mode) => {
        it.each([
            { name: "full", changed: 7, expectedKept: 4, cutAt: 5 },
            { name: "range", range: { start: 3, end: 12 }, changed: 9, expectedKept: 5, cutAt: 7 },
            { name: "stopped", stopAt: 9, changed: 5, expectedKept: 2, cutAt: 3 },
        ])("cuts at the pass that read the edit in a $name rebuild and reproduces every published row", async (scenario) => {
            const source = fixture(undefined, 3);
            const db = memoryDb();
            const uninterruptedDb = memoryDb();
            const { range, stopAt, changed, expectedKept, cutAt } = scenario;
            const options = { range, stopAt, windows: mode === "windows" };
            try {
                if (range)
                    for (const handle of [db, uninterruptedDb])
                        seedLive(handle, [
                            [1, 2],
                            [3, 12],
                            [13, 14],
                        ]);
                let before: ReturnType<typeof staged> = [];
                const first = await source.run(db, {
                    ...options,
                    onCheck: () => {
                        before = staged(db);
                        source.edit(changed);
                    },
                });
                expect(first.published).toBe(false);
                expect(first.prompts[first.starts.indexOf(cutAt)]).toContain(
                    `Original text for message ${changed}`,
                );
                expect(first.prompts[first.starts.indexOf(cutAt) - 1]).not.toContain(
                    `Original text for message ${changed}`,
                );
                expect(staged(db)).toEqual(before.slice(0, expectedKept));
                expect(first.message).toContain(
                    `Kept ${expectedKept - (range ? 1 : 0)} rebuilt summaries`,
                );

                const resumed = await source.run(db, options);
                const uninterrupted = await source.run(uninterruptedDb, options);
                expect(resumed.published).toBe(true);
                expect(uninterrupted.published).toBe(true);
                expect(resumed.starts[0]).toBe(cutAt);
                expect(resumed.prompts[0]).toEqual(
                    uninterrupted.prompts[uninterrupted.starts.indexOf(cutAt)],
                );
                expect(live(db)).toEqual(live(uninterruptedDb));
                expect(stagedFacts(db)).toEqual([]);
            } finally {
                source.unregister();
                db.close();
                uninterruptedDb.close();
            }
        });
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
            expect(stagedFacts(db)).toEqual([
                expect.objectContaining({ category: markerCategory, pass_number: 1 }),
            ]);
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
            expect(stagedFacts(db)).toEqual([
                expect.objectContaining({ category: markerCategory, pass_number: 3 }),
            ]);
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

    it.each([
        { windows: false, pauseAgain: false },
        { windows: true, pauseAgain: false },
        { windows: false, pauseAgain: true },
    ])("rebuilds the whole history after reopening a cut prefix ($windows, $pauseAgain)", async ({
        windows,
        pauseAgain,
    }) => {
        const source = fixture();
        const uninterruptedDb = memoryDb();
        const { dir, cleanup } = createTestTempDir("recomp-cut-restart-");
        const path = join(dir, "context.db");
        let db = new Database(path);
        try {
            initializeDatabase(db);
            seedLive(db, [[1, 12]]);
            expect((await source.run(db, { windows, onCheck: () => source.edit(7) })).message).toBe(
                keptSix,
            );
            expect(getRecompStaging(db, sessionId)).toMatchObject({
                keptByCut: true,
                passCount: 3,
                facts: [],
            });
            if (pauseAgain) {
                const paused = await source.run(db, { windows, stopAt: 9 });
                expect(paused.message).toStartWith("## Magic Recomp — Paused");
                expect(paused.starts).toContain(7);
                expect(getRecompStaging(db, sessionId)).toMatchObject({
                    keptByCut: true,
                    passCount: 4,
                });
                expect(stagedFacts(db)).toContainEqual(
                    expect.objectContaining({ category: markerCategory, pass_number: 4 }),
                );
            }
            source.edit(3);
            db.close();
            db = new Database(path);
            const resumed = await source.run(db, { windows });
            expect(resumed.starts).toEqual(allPassStarts);
            expect(resumed.message).toContain("could not be verified after a restart");
            expect(resumed.message).toContain("Rebuilt 12 compartments across 6 historian passes");
            expect(resumed.published).toBe(true);
            expect((await source.run(uninterruptedDb, { windows })).published).toBe(true);
            expect(live(db)).toEqual(live(uninterruptedDb));
            expect(stagedFacts(db)).toEqual([]);
        } finally {
            source.unregister();
            db.close();
            uninterruptedDb.close();
            cleanup();
        }
    });

    it("still resumes an ordinary paused rebuild after reopening the store", async () => {
        const source = fixture();
        const { dir, cleanup } = createTestTempDir("recomp-pause-restart-");
        const path = join(dir, "context.db");
        let db = new Database(path);
        try {
            initializeDatabase(db);
            seedLive(db, [[1, 12]]);
            expect((await source.run(db, { stopAt: 5 })).message).toStartWith(
                "## Magic Recomp — Paused",
            );
            expect(getRecompStaging(db, sessionId)).toMatchObject({
                keptByCut: false,
                passCount: 2,
            });
            source.edit(3);
            db.close();
            db = new Database(path);
            const resumed = await source.run(db);
            expect(resumed.starts).toEqual([5, 7, 9, 11]);
            expect(resumed.published).toBe(true);
            // A plain pause is a known limit: its input digests do not survive a restart.
            expect(live(db)[2]?.p1).toContain("old summary for 3");
        } finally {
            source.unregister();
            db.close();
            cleanup();
        }
    });

    it("restarts an unverified range at its original start without touching the live flanks", async () => {
        const source = fixture();
        const { dir, cleanup } = createTestTempDir("recomp-range-cut-restart-");
        const path = join(dir, "context.db");
        let db = new Database(path);
        const uninterruptedDb = memoryDb();
        const range = { start: 3, end: 12 };
        try {
            initializeDatabase(db);
            for (const handle of [db, uninterruptedDb])
                seedLive(handle, [
                    [1, 2],
                    [3, 12],
                    [13, 14],
                ]);
            const cut = await source.run(db, {
                range,
                windows: true,
                onCheck: () => source.edit(9),
            });
            expect(cut.message).toBe(keptSix);
            expect(getRecompPartialRange(db, sessionId)).toEqual(range);
            source.edit(3);
            db.close();
            db = new Database(path);
            const retry = await source.run(db, { range, windows: true });
            expect(retry.starts).toEqual([3, 5, 7, 9, 11]);
            expect(retry.message).toContain("could not be verified after a restart");
            expect(retry.message).toContain("using 5 historian passes");
            expect(retry.published).toBe(true);
            expect((await source.run(uninterruptedDb, { range, windows: true })).published).toBe(
                true,
            );
            expect(live(db)).toEqual(live(uninterruptedDb));
        } finally {
            source.unregister();
            db.close();
            uninterruptedDb.close();
            cleanup();
        }
    });

    it("records statements and replies for unchanged full, range, and stopped rebuilds", async () => {
        const source = fixture(undefined, 0);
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
