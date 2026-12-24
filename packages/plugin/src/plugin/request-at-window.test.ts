import { afterEach, describe, expect, spyOn, test } from "bun:test";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { appendCompartments } from "../features/magic-context/compartment-storage";
import { runMigrations } from "../features/magic-context/migrations";
import { createScheduler } from "../features/magic-context/scheduler";
import { getTagsBySession } from "../features/magic-context/storage";
import { openDatabase } from "../features/magic-context/storage-db";
import { getOrCreateSessionMeta, updateSessionMeta } from "../features/magic-context/storage-meta";
import { createTagger } from "../features/magic-context/tagger";
import {
    __resetToolDefinitionMeasurements,
    recordToolDefinition,
} from "../features/magic-context/tool-definition-tokens";
import { preloadTokenizer } from "../hooks/magic-context/read-session-formatting";
import type { MessageLike } from "../hooks/magic-context/tag-messages";
import { createTransform, type TransformDeps } from "../hooks/magic-context/transform";
import { recordUsageRefusal } from "../hooks/magic-context/transform-context-state";
import * as logger from "../shared/logger";
import { clearModelsDevCache, refreshModelLimitsFromApi } from "../shared/models-dev-cache";
import { createTestTempDirFromPath } from "../shared/test-temp-dir";
import { createMessagesTransformHandler } from "./messages-transform";
import { OpenCode1RefusalCounts } from "./provider-refusal-v1";

/**
 * A session whose system prompt alone is above the execute threshold, so the
 * emergency drop can never reach its usual target. The real OpenCode 1 message
 * wrapper serves every pass.
 */
const WINDOW = 60_000;
const PROVIDER = "anthropic";
const MODEL = "claude-opus-5-5";
const OTHER_MODEL = "claude-sonnet-5-5";
/** About 42,000 provider tokens: above the 39,000 ceiling, below the window. */
const LARGE_SYSTEM = " the".repeat(28_000);
/** About 60,500 provider tokens: over the window on its own. */
const OVER_WINDOW_SYSTEM = " the".repeat(40_000);

let closeOpen: (() => void) | undefined;
afterEach(() => {
    closeOpen?.();
    closeOpen = undefined;
    __resetToolDefinitionMeasurements();
    clearModelsDevCache();
});

async function openSession(
    options: {
        system?: string;
        subagent?: boolean;
        /** One open turn of two steps with this many words of signed thinking and tiny outputs. */
        thinkingWords?: number;
    } = {},
) {
    await preloadTokenizer();
    const dir = createTestTempDirFromPath(join(tmpdir(), "request-at-window-"));
    const db = openDatabase(join(dir, "context.db"))!;
    runMigrations(db);
    closeOpen = () => db.close();
    await refreshModelLimitsFromApi({
        config: {
            providers: async () => ({
                data: {
                    providers: [
                        {
                            id: PROVIDER,
                            models: {
                                [MODEL]: { limit: { input: WINDOW } },
                                [OTHER_MODEL]: { limit: { input: WINDOW } },
                            },
                        },
                    ],
                },
            }),
        },
    });
    const system = options.system ?? LARGE_SYSTEM;
    const sessionId = "at-window";
    getOrCreateSessionMeta(db, sessionId);
    updateSessionMeta(db, sessionId, {
        isSubagent: options.subagent !== false,
        systemPromptTokens: Math.round(system.length / 4),
    });
    let modelID = MODEL;
    const contextUsageMap: TransformDeps["contextUsageMap"] = new Map();
    const liveModelBySession = new Map([[sessionId, { providerID: PROVIDER, modelID }]]);
    const transform = createTransform({
        db,
        tagger: createTagger(),
        scheduler: createScheduler({ executeThresholdPercentage: 65 }),
        contextUsageMap,
        historyRefreshSessions: new Set(),
        pendingMaterializationSessions: new Set(),
        deferredHistoryRefreshSessions: new Set(),
        deferredMaterializationSessions: new Set(),
        lastHeuristicsTurnId: new Map(),
        liveModelBySession,
        getModelKey: () => `${PROVIDER}/${modelID}`,
        historianRunnable: false,
        client: {
            session: { get: async () => ({ data: { directory: dir } }) },
        } as unknown as TransformDeps["client"],
        memoryConfig: { enabled: false, injectionBudgetTokens: 1000, autoPromote: false },
    });
    const counts = new OpenCode1RefusalCounts();
    const handler = createMessagesTransformHandler({
        magicContext: { "experimental.chat.messages.transform": transform } as never,
        compactionOff: false,
        providerRefusalCounts: counts,
    });
    const route = () => {
        counts.recordChatRoute(sessionId, PROVIDER, modelID, "default");
        recordToolDefinition(PROVIDER, modelID, "default", "bash", "Run a step", {}, sessionId);
    };
    route();
    const step = (index: number, parts: MessageLike["parts"]): MessageLike => ({
        info: {
            id: `step-${index}`,
            role: "assistant",
            sessionID: sessionId,
            providerID: PROVIDER,
            modelID: MODEL,
        },
        parts,
    });
    const call = (index: number, output: string) => ({
        type: "tool",
        tool: "bash",
        callID: `step-${index}`,
        state: { status: "completed", input: { command: `step-${index}` }, output },
    });
    const messages: MessageLike[] = [
        {
            info: { id: "user-1", role: "user", sessionID: sessionId },
            parts: [{ type: "text", text: "Investigate the build." }],
        },
    ];
    if (!options.thinkingWords)
        messages.push(
            step(0, [call(0, `0${" the".repeat(5_000)}`)]),
            step(1, [call(1, `1${" the".repeat(5_000)}`)]),
            {
                info: { id: "user-2", role: "user", sessionID: sessionId },
                parts: [{ type: "text", text: "Go on." }],
            },
        );
    const pass = async () => {
        const lines: string[] = [];
        const spy = spyOn(logger, "sessionLog").mockImplementation((_id, ...rest) => {
            lines.push(rest.map(String).join(" "));
        });
        const output = { messages: structuredClone(messages) };
        let refused = false;
        try {
            await handler({}, output as never);
        } catch {
            refused = true;
        } finally {
            spy.mockRestore();
        }
        counts.captureSessionEnvelope(sessionId, PROVIDER, modelID, [system]);
        return {
            refused,
            served: JSON.stringify(output.messages),
            planner: lines.filter((line) => line.startsWith("emergency tiered drop")),
            strips: lines.filter((line) => line.startsWith("proactive thinking strip: busting")),
        };
    };
    // The first pass of a process resets any saved reading, so serve it first.
    await pass();
    // It also renders a primary session's history head for the first time, which
    // takes thinking along, so the open turn's thinking comes after it.
    if (options.thinkingWords)
        for (const index of [0, 1])
            messages.push(
                step(index, [
                    {
                        type: "reasoning",
                        text: `${index}${" thought".repeat(options.thinkingWords)}`,
                        metadata: { anthropic: { signature: `sig-${index}` } },
                    },
                    call(index, "ok"),
                ]),
            );
    return {
        pass,
        db,
        sessionId,
        contextUsageMap,
        dropped: () =>
            getTagsBySession(db, sessionId).filter(
                (tag) => tag.type === "tool" && tag.status === "dropped",
            ).length,
        /** The provider accepted the last request and reported this input. */
        reading(inputTokens: number, model = MODEL, at = Date.now()) {
            const percentage = (inputTokens / WINDOW) * 100;
            updateSessionMeta(db, sessionId, {
                lastContextPercentage: percentage,
                lastInputTokens: inputTokens,
                lastUsageContextLimit: WINDOW,
                lastObservedModelKey: `${PROVIDER}/${model}`,
                lastResponseTime: at,
            });
            contextUsageMap.set(sessionId, {
                usage: { inputTokens, percentage },
                hasUsageTokens: true,
                updatedAt: at,
            });
        },
        /** The provider refused the last request for its size. */
        refuse() {
            counts.observeEvent("message.updated", {
                info: {
                    sessionID: sessionId,
                    id: "failed-assistant",
                    role: "assistant",
                    providerID: PROVIDER,
                    modelID,
                    error: {
                        name: "ContextOverflowError",
                        data: { message: "prompt is too long" },
                    },
                },
            });
        },
        say(text: string) {
            messages.push({
                info: { id: `user-${messages.length}`, role: "user", sessionID: sessionId },
                parts: [{ type: "text", text }],
            });
        },
        switchModel(next: string) {
            modelID = next;
            liveModelBySession.set(sessionId, { providerID: PROVIDER, modelID });
            route();
        },
    };
}

describe("OpenCode 1: a request at the window whose fixed part is above the ceiling", () => {
    test("drops all old tool output at 95% of the window by the provider's own reading", async () => {
        const s = await openSession();
        s.reading(58_000);
        const { planner, served } = await s.pass();
        expect(planner.join("\n")).toContain("drop at the window: all 2 tags");
        expect(s.dropped()).toBe(2);
        expect(served).not.toContain(" the the the");
        // The next pass replays the drop: one rewrite, not one per pass.
        s.reading(45_000);
        expect((await s.pass()).served).toBe(served);
    });

    test("drops nothing between 85% and 95%", async () => {
        const s = await openSession();
        s.reading(56_900);
        const { planner } = await s.pass();
        expect(planner.join("\n")).not.toContain("drop at the window");
        expect(s.dropped()).toBe(0);
    });

    test("drops nothing when the request would still not fit", async () => {
        const s = await openSession({ system: OVER_WINDOW_SYSTEM });
        s.reading(76_500);
        const { planner } = await s.pass();
        expect(planner.join("\n")).toContain("dropping all 2 tags would not make it fit");
        expect(s.dropped()).toBe(0);
    });

    test("drops nothing at 95% by a local count alone, and drops after a refusal", async () => {
        const s = await openSession();
        // No provider reading: the pass sizes its own request, at 95% or more.
        const local = await s.pass();
        expect(local.planner.join("\n")).toContain("already exceeds ceiling");
        expect(s.dropped()).toBe(0);
        s.refuse();
        s.say("Continue.");
        const after = await s.pass();
        expect(after.planner.join("\n")).toContain("provider size refusal");
        expect(after.planner.join("\n")).toContain("drop at the window");
        expect(s.dropped()).toBe(2);
    });

    test("drops nothing after a refusal when the next message alone would not fit", async () => {
        // The drop alone would make the refused request fit, with about 7,000 to spare.
        const s = await openSession({ system: " the".repeat(31_000) });
        s.reading(12_000);
        s.refuse();
        s.say(" the".repeat(10_000));
        const { planner, refused } = await s.pass();
        expect(planner.join("\n")).toContain("would not make it fit");
        expect(refused).toBe(true);
        expect(s.dropped()).toBe(0);
    });

    test("a long message after a refusal does not hide a fixed part that is too large", async () => {
        // The message is larger than what the fixed part exceeds the ceiling by, so
        // taking it off the refused size, which never held it, would look repairable.
        const s = await openSession();
        s.reading(12_000);
        s.refuse();
        s.say(" the".repeat(13_000));
        const { planner, refused } = await s.pass();
        expect(planner.join("\n")).toContain("would not make it fit");
        expect(refused).toBe(true);
        expect(s.dropped()).toBe(0);
    });

    test("a subagent still tries the drop when only its own count says it can't fit", async () => {
        // Nothing makes room after a subagent's pass, and the refused size is a
        // local count, so it must not stop a drop that may let the agent go on.
        for (const [system, reading, next] of [
            // The fixed part leaves room, but the message fills the window alone.
            [" the".repeat(2_000), 12_000, 60_000],
            // The fixed part is above the ceiling, and the reading holds less of it.
            [LARGE_SYSTEM, 57_200, 13_000],
        ] as const) {
            const s = await openSession({ system });
            s.reading(reading);
            s.refuse();
            s.say(" the".repeat(next));
            const { planner } = await s.pass();
            expect(planner.join("\n")).toContain("emergency tiered drop: ");
            expect(s.dropped()).toBe(2);
            closeOpen?.();
        }
    });

    for (const subagent of [true, false])
        test(`a refused request that is almost only its own thinking is sent without it (${subagent ? "subagent" : "primary"})`, async () => {
            const s = await openSession({
                system: " the".repeat(2_000),
                subagent,
                thinkingWords: 17_000,
            });
            // The last accepted reading is low: only the refusal shows the size.
            s.reading(12_000);
            s.refuse();
            const { refused, served, strips } = await s.pass();
            expect(refused).toBe(false);
            expect(served).not.toContain(" thought thought");
            expect(strips).toHaveLength(1);
            expect(strips[0]).toContain(
                "cause=the provider refused the size of the previous request",
            );
            // The next pass replays the removal and has nothing new to remove.
            s.reading(5_000);
            const next = await s.pass();
            expect(next.served).toBe(served);
            expect(next.strips).toEqual([]);
        });

    test("another model's reading at 95% proves nothing about this model", async () => {
        const s = await openSession();
        await s.pass();
        s.reading(58_000, OTHER_MODEL);
        const { planner } = await s.pass();
        expect(planner.join("\n")).toContain("already exceeds ceiling");
        expect(s.dropped()).toBe(0);
    });

    test("a reading from before a refused turn and a newer summary proves nothing", async () => {
        const s = await openSession({ subagent: false });
        const now = Date.now();
        s.reading(58_000, MODEL, now - 3_000);
        // The turn was refused, but the refused request could not be measured, and
        // a summary has replaced part of the history the reading described.
        recordUsageRefusal(s.db, s.sessionId, now - 2_000);
        appendCompartments(s.db, s.sessionId, [
            {
                sequence: 0,
                startMessage: 1,
                endMessage: 1,
                startMessageId: "user-1",
                endMessageId: "user-1",
                title: "Start",
                content: "The build is investigated.",
                p1: "The build is investigated.",
                p2: "The build is investigated.",
                p3: "Build investigated.",
                p4: "Build.",
            },
        ]);
        const { planner } = await s.pass();
        expect(planner.join("\n")).toContain("already exceeds ceiling");
        expect(planner.join("\n")).not.toContain("drop at the window");
        expect(s.dropped()).toBe(0);
    });

    test("a refusal on one model does not count after a switch to another", async () => {
        const s = await openSession();
        s.reading(12_000, OTHER_MODEL);
        // The host reports the refused size as the session's usage.
        s.contextUsageMap.set(s.sessionId, {
            usage: { inputTokens: 61_000, percentage: 101 },
            hasUsageTokens: true,
            updatedAt: Date.now(),
        });
        s.refuse();
        s.switchModel(OTHER_MODEL);
        s.say("Continue.");
        const { planner } = await s.pass();
        expect(planner.join("\n")).not.toContain("drop at the window");
        expect(s.dropped()).toBe(0);
    });
});
