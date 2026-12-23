import { afterEach, beforeEach, describe, expect, spyOn, test } from "bun:test";
import { mkdirSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { appendCompartments, getCompartments } from "../features/magic-context/compartment-storage";
import { createScheduler } from "../features/magic-context/scheduler";
import {
    closeDatabase,
    getTagsBySession,
    openDatabase,
    updateSessionMeta,
} from "../features/magic-context/storage";
import {
    getOverflowState,
    recordOverflowDetected,
    resetEmergencyRecoveryRegistryForTest,
} from "../features/magic-context/storage-meta-persisted";
import { createTagger } from "../features/magic-context/tagger";
import {
    __resetToolDefinitionMeasurements,
    recordToolDefinition,
} from "../features/magic-context/tool-definition-tokens";
import { getActiveCompartmentRun } from "../hooks/magic-context/compartment-runner";
import { queueDropsForCompartmentalizedMessages } from "../hooks/magic-context/compartment-runner-drop-queue";
import * as incremental from "../hooks/magic-context/compartment-runner-incremental";
import { holdOverflowResendHint } from "../hooks/magic-context/provider-overflow-notice";
import { preloadTokenizer } from "../hooks/magic-context/read-session-formatting";
import type { MessageLike } from "../hooks/magic-context/tag-messages";
import { createTransform, type TransformDeps } from "../hooks/magic-context/transform";
import * as compartmentPhase from "../hooks/magic-context/transform-compartment-phase";
import * as logger from "../shared/logger";
import { clearModelsDevCache, refreshModelLimitsFromApi } from "../shared/models-dev-cache";
import { Database } from "../shared/sqlite";
import { closeQuietly } from "../shared/sqlite-helpers";
import { cleanupTestTempDir, createTestTempDirFromPath } from "../shared/test-temp-dir";
import { createMessagesTransformHandler } from "./messages-transform";
import { OpenCode1RefusalCounts } from "./provider-refusal-v1";

/**
 * After a provider size refusal, a primary session drops old tool output first
 * and waits for its historian only when that does not make the request fit. The
 * historian's model call is replaced by one the test finishes when it wants, so
 * a pass that waits stays pending until then.
 */
const WINDOW = 60_000;
const PROVIDER = "anthropic";
const MODEL = "claude-opus-5-5";
const OTHER_MODEL = "claude-sonnet-5-5";
const SESSION = "drop-first";
const words = (count: number) => " the".repeat(count);

let dir: string;
let historianMayFinish = false;
let releaseHistorian: () => void = () => {};
function finishHistorian(): void {
    historianMayFinish = true;
    releaseHistorian();
}
const originalXdgDataHome = process.env.XDG_DATA_HOME;

beforeEach(async () => {
    await preloadTokenizer();
    historianMayFinish = false;
    dir = createTestTempDirFromPath(join(tmpdir(), "drop-first-"));
    process.env.XDG_DATA_HOME = dir;
    const limit = { input: WINDOW };
    await refreshModelLimitsFromApi({
        config: {
            providers: async () => ({
                data: {
                    providers: [
                        { id: PROVIDER, models: { [MODEL]: { limit }, [OTHER_MODEL]: { limit } } },
                    ],
                },
            }),
        },
    });
});

afterEach(async () => {
    // A run left waiting would outlive its test.
    finishHistorian();
    await getActiveCompartmentRun(SESSION)?.promise;
    resetEmergencyRecoveryRegistryForTest();
    __resetToolDefinitionMeasurements();
    clearModelsDevCache();
    closeDatabase();
    if (originalXdgDataHome === undefined) delete process.env.XDG_DATA_HOME;
    else process.env.XDG_DATA_HOME = originalXdgDataHome;
    cleanupTestTempDir(dir);
});

interface Options {
    /** Size of the system prompt; the default leaves the fixed part small. */
    systemTokens?: number;
    /** Tool outputs of about 7,800 provider tokens each. */
    outputs?: number;
    /** Words in each tool output. */
    outputWords?: number;
    /** Size of the first prompt, which no drop can remove. */
    promptTokens?: number;
    historianRunnable?: boolean;
    /** A stored summary whose last message the host no longer has. */
    lostBoundary?: boolean;
    /** Historian runs that publish a summary; later ones find nothing. */
    publishing?: number;
    /** Messages one historian run summarizes. */
    summarized?: number;
}

function conversation(options: Options): MessageLike[] {
    const messages: MessageLike[] = [];
    for (let n = 0; n < (options.outputs ?? 12); n++) {
        messages.push(
            {
                info: { id: `m${2 * n}`, role: "user", sessionID: SESSION },
                parts: [
                    {
                        type: "text",
                        text: `Step ${n}.${n === 0 ? words(options.promptTokens ?? 0) : ""}`,
                    },
                ],
            },
            {
                info: {
                    id: `m${2 * n + 1}`,
                    role: "assistant",
                    sessionID: SESSION,
                    providerID: PROVIDER,
                    modelID: MODEL,
                },
                parts: [
                    {
                        type: "tool",
                        tool: "bash",
                        callID: `call-${n}`,
                        state: {
                            status: "completed",
                            input: { command: `step-${n}` },
                            output: `output-${n}${words(options.outputWords ?? 5_000)}`,
                        },
                    },
                    { type: "text", text: `Done with step ${n}.` },
                ],
            },
        );
    }
    messages.push({
        info: { id: `m${messages.length}`, role: "user", sessionID: SESSION },
        parts: [{ type: "text", text: "Go on." }],
    });
    return messages;
}

/** The host's own store, which the historian's boundary is read from. */
function writeHostStore(messages: readonly MessageLike[]): void {
    const path = join(dir, "opencode", "opencode.db");
    mkdirSync(dirname(path), { recursive: true });
    const raw = new Database(path);
    try {
        raw.exec(`
            CREATE TABLE IF NOT EXISTS message (id TEXT PRIMARY KEY, session_id TEXT NOT NULL, time_created INTEGER NOT NULL, time_updated INTEGER NOT NULL, data TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS part (id INTEGER PRIMARY KEY AUTOINCREMENT, message_id TEXT NOT NULL, session_id TEXT NOT NULL, time_created INTEGER NOT NULL, time_updated INTEGER NOT NULL, data TEXT NOT NULL);
            DELETE FROM message; DELETE FROM part;
        `);
        messages.forEach((message, index) => {
            raw.prepare(
                "INSERT INTO message (id, session_id, time_created, time_updated, data) VALUES (?, ?, ?, ?, ?)",
            ).run(message.info.id!, SESSION, index + 1, index + 1, JSON.stringify(message.info));
            for (const part of message.parts)
                raw.prepare(
                    "INSERT INTO part (message_id, session_id, time_created, time_updated, data) VALUES (?, ?, ?, ?, ?)",
                ).run(message.info.id!, SESSION, index + 1, index + 1, JSON.stringify(part));
        });
    } finally {
        closeQuietly(raw);
    }
}

async function openSession(options: Options = {}) {
    const all = conversation(options);
    // A first pass over a history larger than the window has its own rules, so
    // the session starts small and grows.
    const messages = all.slice(0, 1);
    writeHostStore(messages);
    const db = openDatabase()!;
    const systemTokens = options.systemTokens ?? 2_000;
    updateSessionMeta(db, SESSION, { systemPromptTokens: systemTokens });
    let modelID = MODEL;
    const liveModelBySession = new Map([[SESSION, { providerID: PROVIDER, modelID }]]);
    const deferredHistoryRefreshSessions = new Set<string>();
    const notices: string[] = [];
    const toasts: string[] = [];
    const contextUsageMap: TransformDeps["contextUsageMap"] = new Map();
    const transform = createTransform({
        db,
        tagger: createTagger(),
        scheduler: createScheduler({ executeThresholdPercentage: 65 }),
        contextUsageMap,
        historyRefreshSessions: new Set(),
        pendingMaterializationSessions: new Set(),
        deferredHistoryRefreshSessions,
        deferredMaterializationSessions: new Set(),
        lastHeuristicsTurnId: new Map(),
        liveModelBySession,
        getModelKey: () => `${PROVIDER}/${modelID}`,
        getNotificationParams: () => ({
            agent: "build",
            providerId: PROVIDER,
            modelId: modelID,
        }),
        historianRunnable: options.historianRunnable !== false,
        storeGeneration: "v1",
        directory: dir,
        client: {
            session: {
                get: async () => ({ data: { directory: dir } }),
                abort: async () => ({ data: true }),
                prompt: async (input: unknown) => {
                    toasts.push(JSON.stringify(input));
                    return {};
                },
            },
        } as unknown as TransformDeps["client"],
        hostRefusalNotice: async (_client, _session, notice) => {
            notices.push(notice);
        },
        hostRefuse: async () => {},
        memoryConfig: { enabled: false, injectionBudgetTokens: 1000, autoPromote: false },
    });
    const counts = new OpenCode1RefusalCounts();
    const handler = createMessagesTransformHandler({
        magicContext: { "experimental.chat.messages.transform": transform } as never,
        compactionOff: false,
        providerRefusalCounts: counts,
    });
    const route = () => {
        counts.recordChatRoute(SESSION, PROVIDER, modelID, "build");
        recordToolDefinition(PROVIDER, modelID, "build", "bash", "Run a step", {}, SESSION);
    };
    route();

    let runs = 0;
    // A run starts in the background, a moment after the pass goes on.
    let started: () => void = () => {};
    const historianStarted = new Promise<void>((resolve) => {
        started = resolve;
    });
    const historian = spyOn(incremental, "runCompartmentAgent").mockImplementation(async (deps) => {
        runs += 1;
        started();
        if (!historianMayFinish)
            await new Promise<void>((resolve) => {
                releaseHistorian = resolve;
            });
        updateSessionMeta(db, SESSION, { compartmentInProgress: false });
        if (runs > (options.publishing ?? Number.POSITIVE_INFINITY)) return;
        const start = deps.boundarySnapshot?.offset ?? 1;
        const end = start + (options.summarized ?? 4) - 1;
        appendCompartments(db, SESSION, [
            {
                sequence: getCompartments(db, SESSION).length,
                startMessage: start,
                endMessage: end,
                startMessageId: `m${start - 1}`,
                endMessageId: `m${end - 1}`,
                title: "Early steps",
                content: "The early steps were run.",
                p1: "The early steps were run.",
                p2: "The early steps were run.",
                p3: "Early steps run.",
                p4: "Early steps.",
            },
        ]);
        // Publishing also queues drops for what the summary covers.
        await queueDropsForCompartmentalizedMessages(db, SESSION, end);
        deps.onCompartmentStatePublished?.(SESSION);
    });

    /** Start a pass; it reports `waiting` as soon as it waits for the historian. */
    const start = async () => {
        const lines: string[] = [];
        let onWait: (() => void) | undefined;
        const waiting = new Promise<"waiting">((resolve) => {
            onWait = () => resolve("waiting");
        });
        const spy = spyOn(logger, "sessionLog").mockImplementation((_id, ...rest) => {
            const line = rest.map(String).join(" ");
            lines.push(line);
            if (/^transform: blocking at /.test(line)) onWait?.();
        });
        const output = { messages: structuredClone(messages) };
        const done = handler({}, output as never)
            .then(
                () => "sent" as const,
                () => "refused" as const,
            )
            .finally(() => {
                spy.mockRestore();
                if (modelID === MODEL)
                    counts.captureSessionEnvelope(SESSION, PROVIDER, modelID, [
                        words(systemTokens),
                    ]);
            });
        const first = await Promise.race([done, waiting]);
        return {
            first,
            /** Let the historian finish, then the pass. */
            finish: async () => {
                finishHistorian();
                return await done;
            },
            log: () => lines.join("\n"),
            served: () => JSON.stringify(output.messages),
        };
    };
    const reading = (inputTokens: number) => {
        const percentage = (inputTokens / WINDOW) * 100;
        updateSessionMeta(db, SESSION, {
            lastContextPercentage: percentage,
            lastInputTokens: inputTokens,
            lastUsageContextLimit: WINDOW,
            lastObservedModelKey: `${PROVIDER}/${MODEL}`,
            lastResponseTime: Date.now(),
        });
        contextUsageMap.set(SESSION, {
            usage: { inputTokens, percentage },
            hasUsageTokens: true,
            updatedAt: Date.now(),
        });
    };
    if (options.lostBoundary)
        appendCompartments(db, SESSION, [
            {
                sequence: 0,
                startMessage: 1,
                endMessage: 2,
                startMessageId: "m0",
                endMessageId: "deleted-by-the-host",
                title: "Lost boundary",
                content: "The first step was run.",
                p1: "The first step was run.",
                p2: "The first step was run.",
                p3: "First step run.",
                p4: "First step.",
            },
        ]);
    // The request the provider will refuse goes out on a stale low reading, as
    // after one long turn of tool calls.
    expect((await start()).first).toBe("sent");
    messages.push(...all.slice(1));
    writeHostStore(messages);
    reading(2_000);
    const oversized = await start();
    expect(oversized.first).toBe("sent");
    expect(runs).toBe(0);
    return {
        db,
        start,
        reading,
        runs: () => runs,
        historianStarted,
        notices,
        toasts,
        historian,
        deferredHistoryRefreshSessions,
        /** The provider refuses that request, and the person sends another message. */
        refuse(next = "Continue.") {
            counts.observeEvent("message.updated", {
                info: {
                    sessionID: SESSION,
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
            recordOverflowDetected(
                db,
                SESSION,
                undefined,
                `${PROVIDER}/${MODEL}`,
                "provider_overflow",
            );
            messages.push({
                info: { id: `m${messages.length}`, role: "user", sessionID: SESSION },
                parts: [{ type: "text", text: next }],
            });
            writeHostStore(messages);
        },
        switchModel() {
            modelID = OTHER_MODEL;
            liveModelBySession.set(SESSION, { providerID: PROVIDER, modelID });
            route();
        },
        dropped: () =>
            getTagsBySession(db, SESSION).filter(
                (tag) => tag.type === "tool" && tag.status === "dropped",
            ).length,
    };
}

describe("OpenCode 1: the first message after a provider size refusal", () => {
    test("is sent at once when the drop makes it fit, and the summary lands later", async () => {
        const s = await openSession();
        try {
            s.refuse();
            const pass = await s.start();
            expect(pass.log()).toContain("emergency tiered drop: provider size refusal");
            expect(pass.first).toBe("sent");
            expect(pass.log()).toContain("sending without waiting for the compartment agent");
            expect(s.dropped()).toBeGreaterThan(0);
            // The person is not told to wait, and recovery is over.
            expect(s.toasts.join("\n")).not.toContain("comparting history");
            expect(getOverflowState(s.db, SESSION).needsEmergencyRecovery).toBe(false);
            // The historian runs on in the background, once.
            await s.historianStarted;
            expect(s.runs()).toBe(1);
            expect(getCompartments(s.db, SESSION)).toHaveLength(0);

            s.reading(20_000);
            const during = await s.start();
            expect(during.first).toBe("sent");
            expect(during.served()).toBe(pass.served());

            const run = getActiveCompartmentRun(SESSION);
            expect(run).toBeDefined();
            finishHistorian();
            await run?.promise;
            expect(getCompartments(s.db, SESSION)).toHaveLength(1);
            expect(s.deferredHistoryRefreshSessions.has(SESSION)).toBe(true);
            // It waits for the next rebuild, as any summary published in the background.
            const after = await s.start();
            expect(after.served()).toBe(pass.served());
            s.reading(52_000);
            const rebuilt = await s.start();
            expect(rebuilt.served()).toContain("## 1-4 · Early steps");
            expect(s.runs()).toBe(1);
        } finally {
            s.historian.mockRestore();
        }
    });

    test("waits when the final count is not trusted, and joins the run it already started", async () => {
        const s = await openSession();
        try {
            s.refuse();
            // The refused request was counted; the next one has an unmeasured part.
            __resetToolDefinitionMeasurements();
            const pass = await s.start();
            expect(pass.log()).toContain("emergency tiered drop: provider size refusal");
            expect(pass.log()).toMatch(/drop alone is not enough .*trusted=false/);
            expect(pass.first).toBe("waiting");
            await pass.finish();
            expect(s.runs()).toBe(1);
        } finally {
            s.historian.mockRestore();
        }
    });

    test("waits when the drop alone is not enough, then serves drop and summary together", async () => {
        // About 58,000 tokens stay after the drop: under the window, but over the
        // 95% line a recovery request is held to while history can be summarized.
        const s = await openSession({ promptTokens: 36_000, outputs: 6 });
        try {
            s.refuse();
            const pass = await s.start();
            expect(pass.first).toBe("waiting");
            expect(pass.log()).toContain("the emergency drop alone is not enough");
            expect(await pass.finish()).toBe("sent");
            // The run started before the drop is the one it waited for.
            expect(s.runs()).toBe(1);
            expect(pass.served()).toContain("## 1-4 · Early steps");
            expect(pass.served()).not.toContain("output-0 the");
            // One rebuild: the next pass replays exactly these bytes.
            s.reading(20_000);
            expect((await s.start()).served()).toBe(pass.served());
        } finally {
            s.historian.mockRestore();
        }
    });

    test("starts the second attempt from the host's messages, not from the ones it already edited", async () => {
        // The first attempt takes dropped tool calls out of their messages, which
        // moves the text after them from part 1 to part 0. Prepared from those
        // messages, the text would be saved under the wrong part, and the drops
        // the summary queues for it would find nothing.
        const s = await openSession({ promptTokens: 36_000, outputs: 6 });
        try {
            s.refuse();
            const pass = await s.start();
            expect(pass.first).toBe("waiting");
            expect(s.dropped()).toBeGreaterThan(0);
            expect(await pass.finish()).toBe("sent");
            const replies = getTagsBySession(s.db, SESSION).filter(
                (tag) => tag.type === "message" && /^m(1|3|5|7|9|11):/.test(tag.messageId ?? ""),
            );
            expect(replies.map((tag) => tag.messageId)).toEqual(
                [1, 3, 5, 7, 9, 11].map((n) => `m${n}:p1`),
            );
            // The summary covers the first two steps.
            expect(replies.map((tag) => tag.status)).toEqual([
                "dropped",
                "dropped",
                "active",
                "active",
                "active",
                "active",
            ]);
        } finally {
            s.historian.mockRestore();
        }
    });

    test("counts a run that ended while the drop was tried, instead of starting another", async () => {
        let phase: { mockRestore(): void } | undefined;
        const s = await openSession({ promptTokens: 36_000 });
        try {
            s.refuse();
            finishHistorian();
            // Hold the second attempt until the run the first one started is over.
            const original = compartmentPhase.runCompartmentPhase;
            const attempts: Array<ReturnType<typeof getActiveCompartmentRun>> = [];
            phase = spyOn(compartmentPhase, "runCompartmentPhase").mockImplementation((async (
                args: Parameters<typeof original>[0],
            ) => {
                if (attempts.length > 0) await getActiveCompartmentRun(SESSION)?.promise;
                attempts.push(getActiveCompartmentRun(SESSION));
                return await original(args);
            }) as typeof original);
            const pass = await s.start();
            expect(pass.log()).toContain("the emergency drop alone is not enough");
            expect(await pass.finish()).toBe("sent");
            // The second attempt found no run to wait for.
            expect(attempts).toHaveLength(2);
            expect(attempts[1]).toBeUndefined();
            expect(pass.served()).toContain("## 1-4 · Early steps");
            expect(getActiveCompartmentRun(SESSION)).toBeUndefined();
            expect(s.runs()).toBe(1);
        } finally {
            phase?.mockRestore();
            s.historian.mockRestore();
        }
    });

    test("drops everything after the wait when only the summary and the drop together make it fit", async () => {
        // About 45,000 fixed tokens (above the ceiling) and a 20,000-token prompt:
        // no drop fits until the summary has replaced the prompt.
        const s = await openSession({
            systemTokens: 30_000,
            promptTokens: 13_500,
            publishing: 1,
        });
        try {
            s.refuse();
            const pass = await s.start();
            expect(pass.first).toBe("waiting");
            expect(pass.log()).toContain("would not make it fit");
            expect(s.dropped()).toBe(0);
            expect(await pass.finish()).toBe("sent");
            expect(pass.log()).toContain("drop at the window: all 10 tags");
            expect(s.notices).toEqual([]);
            expect(pass.served()).toContain("## 1-4 · Early steps");
        } finally {
            s.historian.mockRestore();
        }
    });

    test("counts a message sent after the refusal once when it tries again after the wait", async () => {
        // About 47,000 fixed tokens and a 7,500-token message: together they fit
        // once the summary has replaced the 21,000-token prompt, but not if the
        // message were counted twice.
        const s = await openSession({
            systemTokens: 31_300,
            promptTokens: 13_500,
            outputs: 5,
            publishing: 1,
        });
        try {
            s.refuse(words(4_800));
            const pass = await s.start();
            expect(pass.first).toBe("waiting");
            // The first attempt ended with a complete count, which includes it.
            expect(pass.log()).toMatch(/drop alone is not enough .*trusted=true/);
            expect(s.dropped()).toBe(0);
            expect(await pass.finish()).toBe("sent");
            expect(pass.log()).toContain("drop at the window: all 3 tags");
        } finally {
            s.historian.mockRestore();
        }
    });

    test("does not drop more after the wait for tokens the first attempt already won", async () => {
        const s = await openSession({ outputs: 6, publishing: 0 });
        try {
            s.refuse();
            // Without a complete count the second attempt starts from the refused size.
            __resetToolDefinitionMeasurements();
            const pass = await s.start();
            expect(pass.first).toBe("waiting");
            expect(pass.log()).toMatch(/drop alone is not enough .*trusted=false/);
            expect(s.dropped()).toBe(5);
            await pass.finish();
            expect(s.dropped()).toBe(5);
        } finally {
            s.historian.mockRestore();
        }
    });

    test("waits when the history could not be cut at its boundary, although the request fits", async () => {
        // Sent now, it would carry the summary and the messages it covers. The
        // run the pass waits for can publish a boundary the host still has. The
        // refused request was under the window by the local count, so it was sent.
        const s = await openSession({ lostBoundary: true, outputs: 6 });
        try {
            s.refuse();
            const pass = await s.start();
            expect(pass.log()).toMatch(/emergencyReclaimed=[1-9]/);
            expect(pass.first).toBe("waiting");
            expect(await pass.finish()).toBe("sent");
            expect(s.runs()).toBe(1);
        } finally {
            s.historian.mockRestore();
        }
    });

    test("waits when nothing could be dropped, although the local count says it fits", async () => {
        // The provider just refused this content, so the count alone is no proof.
        const s = await openSession({ promptTokens: 30_000, outputs: 6, outputWords: 1 });
        try {
            s.refuse();
            const pass = await s.start();
            expect(pass.log()).toMatch(
                /drop alone is not enough .*trusted=true.*emergencyReclaimed=0/,
            );
            expect(pass.first).toBe("waiting");
            await pass.finish();
        } finally {
            s.historian.mockRestore();
        }
    });

    test("waits at 95% without a refusal, as before", async () => {
        const s = await openSession();
        try {
            s.reading(58_000);
            const pass = await s.start();
            expect(pass.first).toBe("waiting");
            expect(pass.log()).not.toContain("emergency tiered drop");
            await pass.finish();
        } finally {
            s.historian.mockRestore();
        }
    });

    test("does not use a refusal recorded for another model", async () => {
        const s = await openSession();
        try {
            s.refuse();
            s.switchModel();
            s.reading(58_000);
            updateSessionMeta(s.db, SESSION, {
                lastObservedModelKey: `${PROVIDER}/${OTHER_MODEL}`,
            });
            const pass = await s.start();
            expect(pass.first).toBe("waiting");
            expect(pass.log()).not.toContain("running the emergency drop before waiting");
            await pass.finish();
        } finally {
            s.historian.mockRestore();
        }
    });

    test("drops everything and is sent at once when the fixed part is above the ceiling", async () => {
        const s = await openSession({ systemTokens: 27_000, outputs: 5 });
        try {
            s.refuse();
            const pass = await s.start();
            expect(pass.log()).toContain("drop at the window: all 5 tags");
            expect(pass.first).toBe("sent");
            expect(s.dropped()).toBe(5);
            await s.historianStarted;
            expect(s.runs()).toBe(1);
        } finally {
            s.historian.mockRestore();
        }
    });

    test("drops nothing and waits when even a full drop does not fit, then gives the usual notice", async () => {
        // Publishing a summary drops the outputs it covers; without one, any drop
        // here would be the emergency drop's.
        const s = await openSession({ systemTokens: 41_000, outputs: 5, publishing: 0 });
        try {
            s.refuse();
            const pass = await s.start();
            expect(pass.first).toBe("waiting");
            expect(pass.log()).toContain("dropping all 5 tags would not make it fit");
            expect(s.dropped()).toBe(0);
            await pass.finish();
            expect(s.dropped()).toBe(0);
            expect(s.notices).toHaveLength(1);
        } finally {
            s.historian.mockRestore();
        }
    });

    test("drops nothing when the newest step and a long next message hide a fixed part that is too large", async () => {
        // The last reading held the 45,000 fixed tokens and the first output. The
        // second output pushed the request over; the next message fills the rest.
        const s = await openSession({ systemTokens: 30_000, outputs: 2, publishing: 0 });
        try {
            s.reading(53_500);
            s.refuse(words(11_000));
            const pass = await s.start();
            expect(pass.first).toBe("waiting");
            expect(pass.log()).toContain("dropping all 2 tags would not make it fit");
            await pass.finish();
            expect(s.dropped()).toBe(0);
        } finally {
            s.historian.mockRestore();
        }
    });

    test("drops nothing when the fixed part leaves room but the next message fills the window", async () => {
        const s = await openSession({ outputs: 5, publishing: 0 });
        try {
            s.refuse(words(40_000));
            const pass = await s.start();
            expect(pass.first).toBe("waiting");
            expect(pass.log()).toContain("dropping all 5 tags would not make it fit");
            await pass.finish();
            expect(s.dropped()).toBe(0);
        } finally {
            s.historian.mockRestore();
        }
    });

    test("drops after the wait when the summary makes room for a long next message", async () => {
        // A 30,000-token prompt and a 30,000-token message leave no room for any
        // drop to help, until the summary has replaced the prompt.
        const s = await openSession({ outputs: 3, promptTokens: 20_000, publishing: 1 });
        try {
            s.refuse(words(20_000));
            const pass = await s.start();
            expect(pass.first).toBe("waiting");
            expect(pass.log()).toContain("dropping all 3 tags would not make it fit");
            expect(s.dropped()).toBe(0);
            expect(await pass.finish()).toBe("sent");
            expect(pass.served()).toContain("## 1-4 · Early steps");
            expect(s.dropped()).toBe(3);
        } finally {
            s.historian.mockRestore();
        }
    });

    // What the person is told if the provider refuses this request too: to send
    // again only while a further request can still get smaller.
    test("allows the resend hint while a summary is still being written", async () => {
        const s = await openSession();
        try {
            s.refuse();
            const pass = await s.start();
            expect(pass.log()).toContain("sending without waiting for the compartment agent");
            expect(holdOverflowResendHint(SESSION)).toBe(false);
        } finally {
            s.historian.mockRestore();
        }
    });

    test("allows the resend hint after a wait that left older history to summarize", async () => {
        const s = await openSession({ promptTokens: 36_000, outputs: 6 });
        try {
            s.refuse();
            const pass = await s.start();
            expect(await pass.finish()).toBe("sent");
            expect(holdOverflowResendHint(SESSION)).toBe(false);
        } finally {
            s.historian.mockRestore();
        }
    });

    test("holds the resend hint after a wait that summarized the last older history", async () => {
        const s = await openSession({ promptTokens: 36_000, outputs: 6, summarized: 12 });
        try {
            s.refuse();
            const pass = await s.start();
            expect(pass.first).toBe("waiting");
            expect(await pass.finish()).toBe("sent");
            expect(s.runs()).toBe(1);
            expect(holdOverflowResendHint(SESSION)).toBe(true);
        } finally {
            s.historian.mockRestore();
        }
    });

    test("holds the resend hint after a drop of everything with no history to summarize", async () => {
        const s = await openSession({ systemTokens: 27_000, outputs: 1, outputWords: 24_000 });
        try {
            s.refuse();
            const pass = await s.start();
            expect(pass.first).toBe("sent");
            expect(pass.log()).not.toContain("force-starting compartment agent");
            expect(s.dropped()).toBe(1);
            expect(holdOverflowResendHint(SESSION)).toBe(true);
        } finally {
            s.historian.mockRestore();
        }
    });

    test("is sent when no historian can run and the drop makes it fit", async () => {
        const s = await openSession({ historianRunnable: false });
        try {
            s.refuse();
            const pass = await s.start();
            expect(pass.first).toBe("sent");
            expect(s.notices).toEqual([]);
            expect(s.dropped()).toBeGreaterThan(0);
            expect(getOverflowState(s.db, SESSION).needsEmergencyRecovery).toBe(false);
        } finally {
            s.historian.mockRestore();
        }
    });
});
