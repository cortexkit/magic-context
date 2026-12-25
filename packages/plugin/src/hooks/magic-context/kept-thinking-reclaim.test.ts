/// <reference types="bun-types" />
// On a prefix-bound model kept thinking normally leaves only together with an
// edit in front of it. These passes have no such edit: they show when the
// thinking goes all the same because the request needs the room, when it stays,
// and what is logged. OpenCode 1's message shape; the OpenCode 2 runs are in
// v2/hooks/tool-loop-thinking.test.ts.
import { afterEach, describe, expect, spyOn, test } from "bun:test";
import { runMigrations } from "../../features/magic-context/migrations";
import {
    addNote,
    getOrCreateSessionMeta,
    getTagsBySession,
} from "../../features/magic-context/storage";
import { initializeDatabase } from "../../features/magic-context/storage-db";
import {
    addMergedReasoningStrippedIds,
    getMergedReasoningStrippedIds,
    thinkingBindingRecoveryFrozenId,
} from "../../features/magic-context/storage-meta-persisted";
import { addRemovedReasoningIds } from "../../features/magic-context/storage-reasoning-removal";
import { recordServedRewriteEpoch } from "../../features/magic-context/storage-unserved-rewrite";
import { createTagger } from "../../features/magic-context/tagger";
import * as logger from "../../shared/logger";
import { Database } from "../../shared/sqlite";
import { keptThinkingReclaim, keptThinkingTokens } from "./kept-thinking-reclaim";
import { onNoteTrigger } from "./note-nudger";
import { markServedShapeRepair } from "./served-shape-repair";
import { type MessageLike, tagMessages } from "./tag-messages";
import { runPostTransformPhase } from "./transform-postprocess-phase";

type Args = Parameters<typeof runPostTransformPhase>[0];
type Part = Record<string, unknown>;

const WINDOW = 128_000;
const SESSION = "thinking-session";
let db: Database | undefined;
afterEach(() => {
    db?.close();
    db = undefined;
});
function openDb(): Database {
    db = new Database(":memory:");
    initializeDatabase(db);
    return db;
}

/** One task and five steps of thinking plus a small finished call, rebuilt for every pass. */
function loop(options: { thinkingWords?: number; output?: string; droppedCall?: number } = {}) {
    const { thinkingWords = 2_000, output = "ok", droppedCall } = options;
    return [
        {
            info: { id: "u", role: "user", sessionID: SESSION },
            parts: [{ type: "text", text: "Work through the files." }],
        },
        ...[1, 2, 3, 4, 5].map((n) => ({
            info: { id: `s${n}`, role: "assistant", sessionID: SESSION },
            parts: [
                {
                    type: "reasoning",
                    text: `${n}${" thought".repeat(thinkingWords)}`,
                    metadata: { anthropic: { signature: `sig-${n}` } },
                },
                { type: "text", text: `step ${n}` },
                n === droppedCall
                    ? { type: "text", text: "" }
                    : {
                          type: "tool",
                          callID: `call-${n}`,
                          tool: "read",
                          state: { status: "completed", input: { file: `${n}` }, output },
                      },
            ],
        })),
    ] as unknown as MessageLike[];
}

const userMessage = (id: string) =>
    ({
        info: { id, role: "user", sessionID: SESSION },
        parts: [{ type: "text", text: "Go on with the next file." }],
    }) as unknown as MessageLike;
/** A sixth step with little thinking. */
const shortStep = () =>
    ({
        ...loop({ thinkingWords: 200 })[5],
        info: { id: "s6", role: "assistant", sessionID: SESSION },
    }) as MessageLike;

/** One pass of the shared postprocess, tagged as in the real transform. */
async function serve(
    database: Database,
    percentage: number,
    messages: MessageLike[],
    overrides: Partial<Args> = {},
) {
    const tagger = createTagger();
    tagger.initFromDb(SESSION, database);
    const tagged = tagMessages(SESSION, messages, tagger, database);
    const entry = JSON.stringify(messages);
    const lines: string[] = [];
    const spy = spyOn(logger, "sessionLog").mockImplementation((_id, ...rest) => {
        lines.push(rest.map(String).join(" "));
    });
    let result: Awaited<ReturnType<typeof runPostTransformPhase>>;
    try {
        result = await runPostTransformPhase({
            sessionId: SESSION,
            db: database,
            messages,
            ...tagged,
            tags: getTagsBySession(database, SESSION),
            tagger,
            ctxReduceAvailability: { callable: true, frozen: true },
            todowriteAvailability: { callable: true, frozen: true },
            contextUsage: { percentage, inputTokens: Math.round((percentage / 100) * WINDOW) },
            usableWindow: WINDOW,
            emergencyCeilingTokens: WINDOW * 0.65,
            schedulerDecision: percentage >= 65 ? "execute" : "defer",
            schedulerDeferReason: null,
            fullFeatureMode: false,
            canRunCompartments: false,
            awaitedCompartmentRun: false,
            phaseJustAwaitedPublication: false,
            compartmentInProgress: false,
            historyRefreshExplicitBeforePrepare: false,
            deferredHistoryWasPendingAtPassStart: false,
            compartmentInjectionRebuiltFromDb: false,
            rebuiltHistoryFromInitialPrepare: false,
            historyRebuiltThisPass: false,
            canConsumeDeferredLate: false,
            sessionMeta: getOrCreateSessionMeta(database, SESSION),
            currentTurnId: "u",
            pendingMaterializationSessions: new Set(),
            deferredHistoryRefreshSessions: new Set(),
            deferredMaterializationSessions: new Set(),
            lastHeuristicsTurnId: new Map(),
            protectedTagIds: new Set(),
            protectedTagNumbers: new Set(),
            protectedCutoff: null,
            protectedCount: 0,
            pendingCompartmentInjection: null,
            didMutateFromFlushedStatuses: false,
            watermark: 0,
            forceMaterializationPercentage: 85,
            hasRecentReduceCall: false,
            resolvedProviderID: "anthropic",
            resolvedModelID: "claude-opus-5-5",
            thinkingBindingRecoveryEnabledForModel: true,
            activeThinkingTurn: true,
            protectedThinkingMessages: new Set(messages.slice(1)),
            opencode1: true,
            ...overrides,
        } as Args);
    } finally {
        spy.mockRestore();
    }
    // The transform records that the request went out; without it the next pass
    // would rebuild for a change it takes for never served.
    if (result.servedRewriteEpoch !== undefined)
        recordServedRewriteEpoch(database, SESSION, result.servedRewriteEpoch);
    const strips = lines.filter((line) => line.startsWith("proactive thinking strip: busting"));
    return {
        entry,
        served: JSON.stringify(messages),
        thinking: messages.flatMap((message) =>
            (message.parts as Part[]).filter((part) => part.type === "reasoning"),
        ).length,
        cause: strips.map((line) => / cause=(.*)$/.exec(line)?.[1]).join("|"),
        strips: strips.length,
        neighbours: lines.filter((line) => line.startsWith("neighbouring assistant messages:")),
        result,
    };
}
const withSummaryRunning = (database: Database): Partial<Args> => ({
    fullFeatureMode: true,
    sessionMeta: { ...getOrCreateSessionMeta(database, SESSION), compartmentInProgress: true },
});

describe("OpenCode 1 subagent with nothing to drop", () => {
    test("an execute pass below the force band changes no byte and keeps all thinking", async () => {
        const pass = await serve(openDb(), 75, loop());
        expect(pass.result.prefixMutationPermitted).toBe(true);
        expect(pass.served).toBe(pass.entry);
        expect(pass.result.bustedThisPass).toBe(false);
        expect(pass.strips).toBe(0);
    });

    test("nor does it when a step opens with two thinking blocks, one of them redacted", async () => {
        for (const metadata of [{ signature: "sig-2b" }, { redactedData: "opaque" }]) {
            const messages = loop();
            const text = "signature" in metadata ? "a second thought" : "";
            messages[2].parts.splice(1, 0, {
                type: "reasoning",
                text,
                metadata: { anthropic: metadata },
            });
            const pass = await serve(openDb(), 75, messages);
            expect(pass.result.prefixMutationPermitted).toBe(true);
            expect(pass.thinking).toBe(6);
            expect(pass.served).toBe(pass.entry);
            expect(pass.result.bustedThisPass).toBe(false);
            db?.close();
        }
    });

    test("in the force band all thinking goes once, and the next pass serves the same bytes", async () => {
        const database = openDb();
        const first = await serve(database, 87, loop());
        expect(first.thinking).toBe(0);
        expect(first.cause).toMatch(
            /^tool drops could not reach their target \(usage=87\.0%, kept thinking≈\d+\)$/,
        );
        expect(first.result.emergencyReclaimedTokens).toBeGreaterThan(9_000);
        const next = await serve(database, 87, loop());
        expect(next.served).toBe(first.served);
        expect(next.strips).toBe(0);
        expect(next.result.bustedThisPass).toBe(false);
    });

    test("thinking too small to matter stays", async () => {
        const pass = await serve(openDb(), 87, loop({ thinkingWords: 200 }));
        expect(pass.thinking).toBe(5);
        expect(pass.strips).toBe(0);
    });

    test("where tool drops reach the target, that edit takes the thinking along, without this cause", async () => {
        const pass = await serve(
            openDb(),
            87,
            loop({ thinkingWords: 200, output: " the".repeat(12_000) }),
        );
        expect(pass.result.emergency).toBe(true);
        expect(pass.thinking).toBe(0);
        expect(pass.strips).toBe(1);
        expect(pass.cause).toBe("");
    });

    test("a size the provider refused takes the thinking at any reading, however little it is", async () => {
        const pass = await serve(openDb(), 20, loop({ thinkingWords: 200 }), {
            refusedInputTokens: 130_000,
        });
        expect(pass.thinking).toBe(0);
        expect(pass.cause).toMatch(
            /^the provider refused the size of the previous request \(usage=20\.0%, kept thinking≈\d+\)$/,
        );
    });

    test("a history refresh that waits for the project directory does not hold a subagent back", async () => {
        const pass = await serve(openDb(), 87, loop(), {
            freezeM0M1: true,
            directoryPrefixHold: true,
            historyRefreshSessions: new Set([SESSION]),
        });
        expect(pass.thinking).toBe(0);
    });

    test("a local count alone takes it only from 95%", async () => {
        const local = { contextUsageFromEstimate: true };
        expect((await serve(openDb(), 87, loop(), local)).thinking).toBe(5);
        db?.close();
        expect((await serve(openDb(), 95, loop(), local)).thinking).toBe(0);
    });
});

describe("how much kept thinking is worth removing", () => {
    const reclaim = (usableWindow: number, tokens: number) =>
        keptThinkingReclaim({
            sizeRefused: false,
            toolDropsMissTarget: true,
            usagePercentage: 90,
            summaryCanCome: false,
            usableWindow,
            keptThinkingTokens: () => tokens,
        });

    test("at least 2% of a large window, and at least 2,000 tokens in a small one", () => {
        expect(reclaim(1_000_000, 19_999)).toBeNull();
        expect(reclaim(1_000_000, 20_000)?.tokens).toBe(20_000);
        expect(reclaim(50_000, 1_999)).toBeNull();
        expect(reclaim(50_000, 2_000)?.tokens).toBe(2_000);
    });

    test("is counted in provider tokens, not in tokens of the local tokenizer", () => {
        expect(keptThinkingTokens(loop(), 3)).toBe(3 * keptThinkingTokens(loop(), 1));
    });

    test("thinking an earlier pass took out is not counted again", async () => {
        const database = openDb();
        await serve(database, 87, loop());
        const next = await serve(database, 87, [...loop(), shortStep()]);
        expect(next.thinking).toBe(1);
        expect(next.strips).toBe(0);
    });

    test("nor is thinking whose removal was saved by another lane", async () => {
        const database = openDb();
        getOrCreateSessionMeta(database, SESSION);
        addRemovedReasoningIds(database, SESSION, ["s1", "s2", "s3", "s4", "s5"]);
        const pass = await serve(database, 87, [...loop(), shortStep()]);
        expect(pass.thinking).toBe(1);
        expect(pass.strips).toBe(0);
    });
});

describe("passes that must leave kept thinking alone", () => {
    test("one that only saves the exact parts of a choice an older version saved as a plain id", async () => {
        const database = openDb();
        getOrCreateSessionMeta(database, SESSION);
        addMergedReasoningStrippedIds(database, SESSION, ["s2"]);
        const before = await serve(database, 30, loop());
        expect(before.thinking).toBe(4);
        const rebuilding = await serve(database, 75, loop());
        expect(getMergedReasoningStrippedIds(database, SESSION).size).toBe(2);
        expect(rebuilding.served).toBe(before.served);
        expect(rebuilding.strips).toBe(0);
        expect(rebuilding.result.bustedThisPass).toBe(false);
    });

    test("but not one that also removes thinking for the first time", async () => {
        const database = openDb();
        getOrCreateSessionMeta(database, SESSION);
        addMergedReasoningStrippedIds(database, SESSION, ["s2"]);
        // Without the call of step 3, steps 3 and 4 are neighbours.
        const pass = await serve(database, 75, loop({ droppedCall: 3 }));
        expect(pass.neighbours).toHaveLength(1);
        expect(pass.thinking).toBe(0);
        expect(pass.strips).toBe(1);
    });

    test("a held turn: the thinking of the turns before it stays, even in the force band", async () => {
        const messages = [...loop(), userMessage("u2"), shortStep()];
        const pass = await serve(openDb(), 87, messages, {
            activeThinkingPrefixHold: true,
            protectedThinkingMessages: new Set(messages.slice(-1)),
        });
        expect(pass.result.prefixMutationPermitted).toBe(true);
        expect(pass.thinking).toBe(6);
        expect(pass.strips).toBe(0);
    });

    test("a pass without rebuild permission that adds a note to the new user message", async () => {
        const database = openDb();
        runMigrations(database); // the notes table
        const quiet: Partial<Args> = {
            fullFeatureMode: true,
            activeThinkingTurn: false,
            protectedThinkingMessages: new Set(),
        };
        await serve(database, 30, loop(), quiet);
        addNote(database, "session", { sessionId: SESSION, content: "Check the build." });
        onNoteTrigger(database, SESSION, "historian_complete");
        const pass = await serve(database, 30, [...loop(), userMessage("u2")], quiet);
        expect(pass.served).toContain("deferred_notes");
        expect(pass.result.prefixMutationPermitted).toBe(false);
        expect(pass.thinking).toBe(5);
        expect(pass.strips).toBe(0);
    });

    test("compaction off: a rebuild saves no removal, because that mode would not repeat it", async () => {
        const database = openDb();
        // An answer that was served as an empty text and now gets its text back.
        const messages = [...loop(), userMessage("u2")];
        const answer = messages[5];
        answer.parts[1] = { type: "text", text: "" };
        const previous = structuredClone(messages);
        markServedShapeRepair(answer.info, [{ index: 1, text: "[dropped §9§]" }]);
        const pass = await serve(database, 30, messages, {
            compactionOff: true,
            resolvedProviderID: "google-vertex-anthropic",
            activeThinkingTurn: false,
            protectedThinkingMessages: new Set(),
            readLastServedMessages: () => previous,
        });
        expect(pass.served).toContain("[dropped §9§]");
        expect(pass.thinking).toBe(5);
        expect(getMergedReasoningStrippedIds(database, SESSION).size).toBe(0);
    });
});

describe("OpenCode 1 primary session with one huge turn", () => {
    test("without a summary to wait for, the force band takes the thinking", async () => {
        const pass = await serve(openDb(), 87, loop(), { fullFeatureMode: true });
        expect(pass.thinking).toBe(0);
        expect(pass.cause).toContain("tool drops could not reach their target");
    });

    test("with a summary running it waits below 95%, and no longer from there", async () => {
        const database = openDb();
        const waiting = await serve(database, 87, loop(), withSummaryRunning(database));
        expect(waiting.thinking).toBe(5);
        expect(waiting.served).toBe(waiting.entry);
        const full = await serve(database, 96, loop(), withSummaryRunning(database));
        expect(full.thinking).toBe(0);
        expect(full.cause).toContain("usage=96.0%");
    });

    test("with a summary running, a refused size does not wait either", async () => {
        const database = openDb();
        const pass = await serve(database, 20, loop(), {
            ...withSummaryRunning(database),
            refusedInputTokens: 130_000,
        });
        expect(pass.thinking).toBe(0);
    });
});

describe("thinking removed because assistant messages are neighbours", () => {
    // A model that does not bind thinking to the bytes in front of it, so this
    // rule is the only thing that takes any out.
    const unbound: Partial<Args> = {
        resolvedModelID: "claude-opus-4-8",
        thinkingBindingRecoveryEnabledForModel: false,
        activeThinkingTurn: false,
        protectedThinkingMessages: new Set(),
        keepReasoningTokens: 1_000_000,
    };

    test("the pass that removes it says so once, with both counts", async () => {
        const database = openDb();
        const first = await serve(database, 75, loop({ droppedCall: 2 }), unbound);
        expect(first.thinking).toBe(4);
        expect(first.neighbours).toEqual([
            expect.stringMatching(
                /^neighbouring assistant messages: removing 1 thinking part\(s\) from 1 message\(s\);/,
            ),
        ]);
        const next = await serve(database, 75, loop({ droppedCall: 2 }), unbound);
        expect(next.served).toBe(first.served);
        expect(next.neighbours).toEqual([]);
        // A tool loop with all its calls has no neighbours.
        db?.close();
        const complete = await serve(openDb(), 75, loop(), unbound);
        expect(complete.neighbours).toEqual([]);
        expect(complete.served).toBe(complete.entry);
    });

    test("it says nothing about thinking an earlier pass already took out", async () => {
        const recovered = openDb();
        getOrCreateSessionMeta(recovered, SESSION);
        addMergedReasoningStrippedIds(recovered, SESSION, [thinkingBindingRecoveryFrozenId("s3")]);
        const pass = await serve(recovered, 75, loop({ droppedCall: 2 }), unbound);
        expect(getMergedReasoningStrippedIds(recovered, SESSION).has("s3")).toBe(true);
        expect(pass.neighbours).toEqual([]);
        db?.close();
        const removed = openDb();
        getOrCreateSessionMeta(removed, SESSION);
        addRemovedReasoningIds(removed, SESSION, ["s3"]);
        const bound = await serve(removed, 75, loop({ droppedCall: 2 }));
        expect(getMergedReasoningStrippedIds(removed, SESSION).has("s3")).toBe(true);
        expect(bound.neighbours).toEqual([]);
    });

    test("a plain id an older version saved over a tool loop keeps its bytes on every pass", async () => {
        const database = openDb();
        getOrCreateSessionMeta(database, SESSION);
        expect(addMergedReasoningStrippedIds(database, SESSION, ["s2"])).toBe(true);
        const deferred = await serve(database, 30, loop(), unbound);
        expect(deferred.result.prefixMutationPermitted).toBe(false);
        expect(deferred.thinking).toBe(4);
        expect(getMergedReasoningStrippedIds(database, SESSION)).toEqual(new Set(["s2"]));
        // A rebuilding pass saves the exact part: nothing is newly removed.
        const rebuilding = await serve(database, 75, loop(), unbound);
        expect(rebuilding.served).toBe(deferred.served);
        expect(rebuilding.neighbours).toEqual([]);
        expect(getMergedReasoningStrippedIds(database, SESSION).size).toBe(2);
        expect((await serve(database, 30, loop(), unbound)).served).toBe(deferred.served);
    });
});
