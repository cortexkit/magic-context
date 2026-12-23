/// <reference types="bun-types" />

import { afterEach, beforeEach, describe, expect, spyOn, test } from "bun:test";
import { join } from "node:path";
import {
    appendCompartments,
    buildCompartmentBlock,
    type CompartmentInput,
    getCompartments,
    newestCompartmentEnds,
} from "../../features/magic-context/compartment-storage";
import { insertMemory } from "../../features/magic-context/memory/storage-memory";
import { runMigrations } from "../../features/magic-context/migrations";
import { getOrCreateSessionMeta } from "../../features/magic-context/storage";
import { initializeDatabase } from "../../features/magic-context/storage-db";
import { createTagger } from "../../features/magic-context/tagger";
import { Database } from "../../shared/sqlite";
import { canCountFileReads, countPageReads } from "../../shared/sqlite-read-count-test-support";
import { createTestTempDir } from "../../shared/test-temp-dir";
import { registerActiveCompartmentRun } from "./compartment-runner";
import * as inject from "./inject-compartments";
import {
    clearInjectionCache,
    legacyHistoryBlock,
    prepareCompartmentInjection,
    renderCompartmentInjection,
} from "./inject-compartments";
import * as hostTimes from "./read-session-db";
import { createTransform } from "./transform";
import { runCompartmentPhase } from "./transform-compartment-phase";
import type { MessageLike } from "./transform-operations";

const SESSION = "ses_legacy_text";
let db: Database;

function openStore(path = ":memory:"): Database {
    const store = new Database(path);
    initializeDatabase(store);
    runMigrations(store);
    getOrCreateSessionMeta(store, SESSION);
    return store;
}

function compartment(sequence: number, extra: Partial<CompartmentInput> = {}): CompartmentInput {
    return {
        sequence,
        startMessage: sequence,
        endMessage: sequence,
        startMessageId: `m${sequence}`,
        endMessageId: `m${sequence}`,
        title: `Title ${sequence}`,
        content: `Body ${sequence}`,
        p1: `Body ${sequence}`,
        ...extra,
    };
}

function messages(from: number, to: number): MessageLike[] {
    return Array.from({ length: to - from + 1 }, (_, index) => ({
        info: {
            id: `m${from + index}`,
            role: index % 2 ? "assistant" : "user",
            sessionID: SESSION,
        },
        parts: [{ type: "text", text: `raw ${from + index}` }],
    }));
}

/** The statements a pass prepares while `run` executes. */
function statements(store: Database, run: () => void): string[] {
    const spy = spyOn(store, "prepare");
    try {
        run();
        return spy.mock.calls.map(([sql]) => String(sql));
    } finally {
        spy.mockRestore();
    }
}

beforeEach(() => {
    db = openStore();
    clearInjectionCache(SESSION);
});
afterEach(() => {
    clearInjectionCache(SESSION);
    db.close();
});

describe("a pass that serves m[0]/m[1]", () => {
    type Frozen = NonNullable<Parameters<typeof prepareCompartmentInjection>[8]>;
    const cases: Record<
        string,
        {
            rows: CompartmentInput[];
            window: [number, number];
            frozen?: Frozen;
            busting?: boolean;
            /** The end the first pass reports, and the first message left in the window. */
            cut: [string | null | undefined, string];
        }
    > = {
        "first render cuts at the newest compartment": {
            cut: ["m3", "m4"],
            rows: [compartment(1), compartment(2), compartment(3)],
            window: [1, 6],
        },
        "a compartment that stops inside its last message keeps that message": {
            cut: ["m2", "m2"],
            rows: [
                compartment(1),
                compartment(2, { endBlockIndex: 0 }),
                compartment(3, { endMessageId: "m2", startMessageId: "m2" }),
            ],
            window: [1, 6],
        },
        "newer compartments without an end id are skipped": {
            cut: ["m1", "m2"],
            rows: [
                compartment(1),
                ...Array.from({ length: 12 }, (_, index) =>
                    compartment(index + 2, { endMessageId: "" }),
                ),
            ],
            window: [1, 6],
        },
        "no compartment has an end id": {
            cut: ["", "m1"],
            rows: [compartment(1, { endMessageId: "" })],
            window: [1, 6],
        },
        "a saved boundary wins over newer compartments": {
            cut: ["m2", "m2"],
            rows: [compartment(1), compartment(2), compartment(3)],
            window: [1, 6],
            frozen: { hasCachedM0: true, boundary: "m2", partial: true },
            busting: false,
        },
        "a saved pair without a boundary cuts nothing": {
            cut: ["", "m1"],
            rows: [compartment(1), compartment(2)],
            window: [1, 6],
            frozen: { hasCachedM0: true, boundary: null, partial: false },
        },
        "the window starts after the boundary": {
            cut: [null, "m4"],
            rows: [compartment(1), compartment(2)],
            window: [4, 9],
        },
        "no compartments and no memories": { rows: [], window: [1, 3], cut: [undefined, "m1"] },
    };
    for (const [name, { rows, window, frozen, busting, cut }] of Object.entries(cases)) {
        test(`cuts like a legacy pass and leaves its text out: ${name}`, () => {
            appendCompartments(db, SESSION, rows);
            const run = (servesHistoryPair: boolean) => {
                clearInjectionCache(SESSION);
                const live = messages(...window);
                const covered: MessageLike[] = [];
                const results = [0, 1, 2].map(() =>
                    prepareCompartmentInjection(
                        db,
                        SESSION,
                        live,
                        busting ?? true,
                        covered,
                        undefined,
                        undefined,
                        false,
                        frozen,
                        undefined,
                        servesHistoryPair,
                    ),
                );
                return { live, covered, results };
            };
            const legacy = run(false);
            const pair = run(true);
            expect([pair.results[0]?.compartmentEndMessageId, pair.live[0]?.info.id]).toEqual(cut);
            for (const result of legacy.results)
                if (result)
                    expect(result.block).toBe(
                        buildCompartmentBlock(getCompartments(db, SESSION), []),
                    );
            expect(pair).toEqual({
                ...legacy,
                results: legacy.results.map((result) => result && { ...result, block: null }),
            });
        });
    }

    test("re-anchors at the newest compartment in the window", () => {
        appendCompartments(
            db,
            SESSION,
            Array.from({ length: 60 }, (_, index) =>
                compartment(index + 1, index === 30 ? { endBlockIndex: 1 } : {}),
            ),
        );
        const run = (servesHistoryPair: boolean) => {
            clearInjectionCache(SESSION);
            let live: MessageLike[] = [];
            let last: ReturnType<typeof prepareCompartmentInjection> = null;
            // The first pass without the boundary waits; the second re-anchors.
            for (let pass = 0; pass < 2; pass++) {
                live = messages(25, 31);
                last = prepareCompartmentInjection(
                    db,
                    SESSION,
                    live,
                    true,
                    [],
                    undefined,
                    undefined,
                    false,
                    undefined,
                    undefined,
                    servesHistoryPair,
                );
            }
            return {
                ids: live.map((message) => message.info.id),
                end: last?.compartmentEndMessageId,
            };
        };
        expect(run(true)).toEqual({ ids: ["m31"], end: "m31" });
        expect(run(false)).toEqual({ ids: ["m31"], end: "m31" });
    });

    test("reads neither the compartments' text nor the host's message times", () => {
        appendCompartments(
            db,
            SESSION,
            Array.from({ length: 40 }, (_, i) => compartment(i + 1)),
        );
        const times = spyOn(hostTimes, "getMessageTimesFromOpenCodeDb");
        const run = (servesHistoryPair: boolean) =>
            statements(db, () => {
                clearInjectionCache(SESSION);
                prepareCompartmentInjection(
                    db,
                    SESSION,
                    messages(30, 45),
                    true,
                    [],
                    undefined,
                    undefined,
                    true,
                    undefined,
                    undefined,
                    servesHistoryPair,
                );
            }).filter((sql) =>
                /SELECT[^;]*\btitle\b[^;]*\bcontent\b[^;]*FROM compartments WHERE session_id = \? ORDER BY/.test(
                    sql,
                ),
            );
        try {
            expect(run(false)).toHaveLength(1);
            expect(times).toHaveBeenCalledTimes(1);
            expect(run(true)).toEqual([]);
            expect(times).toHaveBeenCalledTimes(1);
        } finally {
            times.mockRestore();
        }
    });

    test.skipIf(!canCountFileReads)(
        "older compartments don't add page reads",
        () => {
            const { dir, cleanup } = createTestTempDir("legacy-text-reads-");
            const measure = (count: number) => {
                const path = join(dir, `${count}.db`);
                const store = openStore(path);
                const body = "Summary text. ".repeat(250);
                appendCompartments(
                    store,
                    SESSION,
                    Array.from({ length: count }, (_, i) =>
                        compartment(i + 1, { content: body, p1: body }),
                    ),
                );
                store.close();
                clearInjectionCache(SESSION);
                return countPageReads(path, (reopened) =>
                    prepareCompartmentInjection(
                        reopened,
                        SESSION,
                        messages(count - 5, count + 5),
                        true,
                        [],
                        undefined,
                        undefined,
                        true,
                        { hasCachedM0: true, boundary: `m${count}`, partial: false },
                        undefined,
                        true,
                    ),
                ).reads;
            };
            try {
                const few = measure(100);
                const many = measure(5000);
                // The rows are counted in an index: about 200 compartments per page.
                expect(many - few).toBeLessThan(5000 / 100);
            } finally {
                cleanup();
            }
        },
        120_000,
    );
});

test("compartment ends are the rows a full read returns, newest first", () => {
    appendCompartments(
        db,
        SESSION,
        Array.from({ length: 700 }, (_, i) =>
            compartment(i + 1, {
                endBlockIndex: i % 5 ? null : i,
                endMessageId: i % 7 ? `m${i}` : "",
            }),
        ),
    );
    appendCompartments(db, "other", [compartment(9999)]);
    // Rows a full read refuses: a missing end id, and values of a wrong type.
    for (const [sequence, damage] of [
        [700, "end_message_id = NULL"],
        [699, "start_message_id = NULL"],
        [650, "content = x'00'"],
        [649, "title = x'00'"],
        [600, "p1 = x'00'"],
        [599, "p4 = x'00'"],
        [500, "importance = 'high'"],
        [499, "legacy = 'no'"],
        [498, "created_at = 'never'"],
        [3, "end_message = 'last'"],
        [2, "episode_type = x'00'"],
    ] as const)
        db.exec(
            `UPDATE compartments SET ${damage} WHERE session_id = '${SESSION}' AND sequence = ${sequence}`,
        );
    const full = getCompartments(db, SESSION);
    expect(full).toHaveLength(700 - 11);
    expect([...newestCompartmentEnds(db, SESSION)]).toEqual(
        full
            .map(({ sequence, endMessage, endMessageId, endBlockIndex }) => ({
                sequence,
                endMessage,
                endMessageId,
                endBlockIndex: endBlockIndex ?? null,
            }))
            .reverse(),
    );
});

test("a compartment published while a pass prepares doesn't move its cut", () => {
    appendCompartments(db, SESSION, [compartment(1), compartment(2)]);
    const prepare = db.prepare.bind(db);
    let published = false;
    // The pass reads the memory block after its first read of the compartment ends
    // and before its second.
    const spy = spyOn(db, "prepare").mockImplementation((sql: string) => {
        if (sql.includes("memory_block_cache") && !published) {
            published = true;
            appendCompartments(db, SESSION, [compartment(3, { endBlockIndex: 0 })]);
        }
        return prepare(sql);
    });
    const live = messages(1, 6);
    try {
        const prepared = prepareCompartmentInjection(
            db,
            SESSION,
            live,
            true,
            [],
            "/project",
            undefined,
            false,
            undefined,
            undefined,
            true,
        );
        expect(published).toBe(true);
        expect(prepared).toMatchObject({ compartmentEndMessage: 2, compartmentEndMessageId: "m2" });
        expect(live[0]?.info.id).toBe("m3");
    } finally {
        spy.mockRestore();
    }
});

test("a session that loses its directory gets the history its cached entry stands for", () => {
    appendCompartments(db, SESSION, [compartment(1), compartment(2)]);
    const pass = (servesHistoryPair: boolean) =>
        prepareCompartmentInjection(
            db,
            SESSION,
            messages(1, 6),
            false,
            [],
            undefined,
            undefined,
            false,
            undefined,
            undefined,
            servesHistoryPair,
        );
    expect(pass(true)?.block).toBeNull();
    const seen = buildCompartmentBlock(getCompartments(db, SESSION), []);
    // Published after the entry was made; a cached entry never shows it.
    appendCompartments(db, SESSION, [compartment(3)]);
    const legacy = pass(false);
    expect(legacy).toMatchObject({ block: seen, rebuiltFromDb: false, compartmentCount: 2 });
    expect(pass(false)?.block).toBe(seen);
});

test("a text built later has the memories and dates of one built at once", () => {
    const project = "git:legacy-text";
    appendCompartments(db, SESSION, [compartment(1), compartment(2)]);
    insertMemory(db, {
        projectPath: project,
        category: "CONSTRAINTS",
        content: "The orchard gate stays shut",
    });
    const day = (id: string) => Date.UTC(2026, 0, Number(id.slice(1)) + 9, 12);
    const times = spyOn(hostTimes, "getMessageTimesFromOpenCodeDb").mockImplementation(
        (_session, ids) => new Map(ids.map((id) => [id, day(id)])),
    );
    const pass = (servesHistoryPair: boolean) =>
        prepareCompartmentInjection(
            db,
            SESSION,
            messages(1, 6),
            false,
            [],
            project,
            undefined,
            true,
            undefined,
            undefined,
            servesHistoryPair,
        );
    try {
        const atOnce = pass(false)?.block;
        expect(atOnce).toContain("The orchard gate stays shut");
        expect(atOnce).toContain("2026-01-10");
        clearInjectionCache(SESSION);
        expect(pass(true)?.block).toBeNull();
        expect(pass(false)?.block).toBe(atOnce as string);
    } finally {
        times.mockRestore();
    }
});

test("rendering refuses a text that was left out instead of sending a request without history", () => {
    appendCompartments(db, SESSION, [compartment(1)]);
    const live = messages(1, 4);
    const prepared = prepareCompartmentInjection(
        db,
        SESSION,
        live,
        true,
        [],
        undefined,
        undefined,
        false,
        undefined,
        undefined,
        true,
    );
    if (!prepared) throw new Error("expected a prepared injection");
    expect(() => legacyHistoryBlock(prepared)).toThrow("legacy history text was not built");
    const before = JSON.stringify(live);
    expect(() => renderCompartmentInjection(SESSION, live, prepared)).toThrow();
    expect(JSON.stringify(live)).toBe(before);
});

describe("the transform", () => {
    async function run(directory: string) {
        appendCompartments(db, SESSION, [compartment(1), compartment(2)]);
        const prepare = spyOn(inject, "prepareCompartmentInjection");
        const output = { messages: messages(1, 6) };
        try {
            await createTransform({
                db,
                directory,
                tagger: createTagger(),
                scheduler: { shouldExecute: () => "defer" },
                contextUsageMap: new Map(),
                historyRefreshSessions: new Set(),
                pendingMaterializationSessions: new Set(),
                lastHeuristicsTurnId: new Map(),
                historianRunnable: false,
                injectDocs: false,
                memoryConfig: { enabled: false, injectionBudgetTokens: 0, autoPromote: false },
            })({}, output);
            return {
                blocks: prepare.mock.results.map(
                    (result) => (result.value as { block: string | null } | null)?.block,
                ),
                wire: JSON.stringify(output.messages),
            };
        } finally {
            prepare.mockRestore();
        }
    }

    test("with a project directory, serves the pair and never builds the legacy text", async () => {
        const { dir, cleanup } = createTestTempDir("legacy-text-project-");
        try {
            const { blocks, wire } = await run(dir);
            expect(blocks).toEqual([null]);
            expect(wire).toContain("<session-history-since>");
            expect(wire).toContain("Body 2");
        } finally {
            cleanup();
        }
    });

    test("without one, sends the legacy text", async () => {
        const text =
            '<compartment start=\\"1\\" end=\\"1\\" title=\\"Title 1\\">\\nBody 1\\n</compartment>';
        const { blocks, wire } = await run("");
        expect(blocks).toEqual([buildCompartmentBlock(getCompartments(db, SESSION), [])]);
        expect(wire).toContain(`<session-history>\\n${text}`);
        expect(wire).not.toContain("<session-history-since>");
    });
});

test.each([
    [true, null],
    [false, expect.stringContaining("Body 1")],
])("a pass that waited for the historian prepares again the same way (pair: %p)", async (servesHistoryPair, block) => {
    appendCompartments(db, SESSION, [compartment(1)]);
    registerActiveCompartmentRun(SESSION, Promise.resolve());
    const usage = { percentage: 96, inputTokens: 192_000 };
    const result = await runCompartmentPhase({
        canRunCompartments: true,
        fullFeatureMode: true,
        servesHistoryPair,
        sessionMeta: { compartmentInProgress: true },
        contextUsage: usage,
        boundaryContextLimit: 200_000,
        boundaryExecuteThresholdPercentage: 65,
        boundaryUsage: usage,
        boundaryUsageSource: "live",
        db,
        sessionId: SESSION,
        resolvedSessionId: SESSION,
        historianChunkTokens: 20_000,
        compartmentDirectory: "/tmp",
        messages: messages(1, 6),
        coveredInstructions: [],
        pendingCompartmentInjection: null,
        deferredHistoryRefreshSessions: new Set(),
        client: {} as never,
    });
    expect(result.awaitedCompartmentRun).toBe(true);
    expect(result.pendingCompartmentInjection?.block).toEqual(block);
});
