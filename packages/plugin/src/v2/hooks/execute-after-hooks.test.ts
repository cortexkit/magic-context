import { afterAll, beforeAll, describe, expect, spyOn, test } from "bun:test";
import { mkdirSync } from "node:fs";
import { join } from "node:path";
import * as configLoader from "../../config";
import { MagicContextConfigSchema } from "../../config/schema/magic-context";
import { closeDatabase, openDatabase } from "../../features/magic-context/storage";
import { resetCtxReduceRegisteredGloballyForTest } from "../../hooks/magic-context/ctx-reduce-availability";
import { CHANNEL1_SENTINEL, type Channel1State } from "../../hooks/magic-context/ctx-reduce-nudge";
import * as budgets from "../../hooks/magic-context/derive-budgets";
import * as transformModule from "../../hooks/magic-context/transform";
import { _resetDreamTimerForTests } from "../../plugin/dream-timer";
import { Database } from "../../shared/sqlite";
import { cleanupTestTempDir, createTestTempDir } from "../../shared/test-temp-dir";
import { createCodeModeCallTracker, OPENCODE2_CODE_MODE_TOOL } from "./code-mode-calls";
import { registerContext } from "./context";
import { modelFacingToolText } from "./model-facing-tool-text";
import * as storageGate from "./storage-gate";
import type { SessionContext, V2Context } from "./types";

// Issue 1147: OpenCode 2's Code Mode `execute` tool runs a script whose tool
// calls fire `execute.before`/`execute.after` with the inner tool's name and the
// outer `execute` call's id. Their results go back to the script, so the
// reminder that asks the agent to call ctx_reduce must not touch or count them.
// A reminder also counts as fired only when the result can carry it to the
// model.

describe("OpenCode 2 Code Mode call tracker", () => {
    test("the reserved tool name is OpenCode 2's Code Mode tool", () => {
        expect(OPENCODE2_CODE_MODE_TOOL).toBe("execute");
    });

    test("a different tool sharing an open execute call's id is nested; the outer call is not", () => {
        const calls = createCodeModeCallTracker();
        calls.started("execute", "call-1");
        calls.started("lookup", "call-1");
        expect(calls.finished("lookup", "call-1")).toBe(true);
        expect(calls.finished("execute", "call-1")).toBe(false);
        // The outer call's own completion forgot the id.
        expect(calls.finished("lookup", "call-1")).toBe(false);
    });

    test("an ordinary call is never nested", () => {
        const calls = createCodeModeCallTracker();
        calls.started("bash", "call-2");
        expect(calls.finished("bash", "call-2")).toBe(false);
    });

    test("ids of calls that never complete are bounded", () => {
        const calls = createCodeModeCallTracker();
        for (let index = 0; index < 300; index++) calls.started("execute", `lost-${index}`);
        expect(calls.finished("lookup", "lost-0")).toBe(false);
        expect(calls.finished("lookup", "lost-299")).toBe(true);
    });
});

const config = MagicContextConfigSchema.parse({
    historian: {
        disable: true,
        maxTokens: 2048,
        opencode: { model: "anthropic/claude-sonnet-4-5" },
    },
    dreamer: { disable: true, inject_docs: false },
    memory: { enabled: false },
    allow_home_project: true,
});
const SESSION = "ses-v2-code-mode";
type ToolHook = (draft: Record<string, unknown>) => unknown;
const toolHooks = new Map<string, ToolHook[]>();
let deps: transformModule.TransformDeps;
let dispose: (() => Promise<void>) | undefined;
let dir: string;
const restores: Array<() => void> = [];
const oldEnv = { XDG_DATA_HOME: process.env.XDG_DATA_HOME, OPENCODE_DB: process.env.OPENCODE_DB };

/** A measured tail whose reclaimable share fires the in-turn reminder. */
function firingState(): Channel1State {
    return {
        baselineU: 150_000,
        baselineT: 180_000,
        turnDeltaU: 0,
        turnDeltaT: 0,
        usableWindow: 128_000,
        realUserTurnCount: 1,
        baselineGeneration: 1,
        computedAt: 1,
        evaluable: true,
        generationInvalidated: false,
        baselineParts: [],
        contentSignature: "issue-1147",
        reducedSinceRefresh: false,
        oldestReclaimableToolTags: [],
    } as Channel1State;
}

async function run(name: string, draft: Record<string, unknown>) {
    for (const hook of toolHooks.get(name) ?? []) await hook(draft);
}

function call(tool: string, id: string, extra: Record<string, unknown> = {}) {
    return {
        tool,
        sessionID: SESSION,
        agent: "build",
        messageID: "msg-1",
        id,
        input: {},
        ...extra,
    };
}

beforeAll(async () => {
    dir = createTestTempDir("mc-v2-code-mode-").dir;
    process.env.XDG_DATA_HOME = dir;
    process.env.OPENCODE_DB = join(dir, "opencode", "opencode.db");
    mkdirSync(join(dir, "opencode"));
    const store = new Database(process.env.OPENCODE_DB);
    store.exec(
        "CREATE TABLE session_message (id TEXT PRIMARY KEY, session_id TEXT, type TEXT, seq INTEGER, time_created INTEGER, data TEXT, time_updated INTEGER); CREATE TABLE session_v2 (id TEXT PRIMARY KEY, directory TEXT NOT NULL);",
    );
    store.close();
    const db = openDatabase(join(dir, "context.db"));
    if (!db) throw new Error("throwaway store unavailable");
    const load = spyOn(configLoader, "loadPluginConfigDetailed").mockReturnValue({
        config,
    } as ReturnType<typeof configLoader.loadPluginConfigDetailed>);
    const probe = spyOn(storageGate, "probeV2StorageAtBoot").mockResolvedValue(db);
    const contextLimit = spyOn(budgets, "resolveKnownHistorianContextLimit").mockReturnValue(
        123456,
    );
    const fake = Object.assign(async () => {}, {
        getRustReplayParticipant: () => null,
        disposeRust: () => {},
    });
    const transform = spyOn(transformModule, "createTransform").mockImplementation((args) => {
        deps = args;
        return fake as unknown as ReturnType<typeof transformModule.createTransform>;
    });
    restores.push(
        () => load.mockRestore(),
        () => probe.mockRestore(),
        () => transform.mockRestore(),
        () => contextLimit.mockRestore(),
    );
    let hook: ((draft: SessionContext) => Promise<void>) | undefined;
    const duties = await registerContext({
        location: { directory: dir },
        agent: { transform: async () => {}, reload: async () => {} },
        model: { list: () => [] },
        storage: { get: async () => undefined, set: async () => {} },
        event: { subscribe: async function* () {} },
        tool: {
            hook: async (name: string, callback: ToolHook) => {
                toolHooks.set(name, [...(toolHooks.get(name) ?? []), callback]);
            },
        },
        session: {
            remove: async () => {},
            compact: async () => {},
            interrupt: async () => ({}),
            hook: async (name: string, callback: typeof hook) => {
                if (name === "context") hook = callback;
            },
            get: async () => ({ location: { directory: dir } }),
        },
    } as unknown as V2Context);
    dispose = duties?.dispose;
    await hook!({
        sessionID: SESSION,
        model: { providerID: "openai", id: "gpt-4.1", limit: { context: 1000000 } },
        agent: "build",
        system: [],
        options: {},
        tools: {},
        messages: [{ id: "u1", role: "user", content: [{ type: "text", text: "hello" }] }],
    });
    expect(deps?.channel1StateBySession).toBeDefined();
});

afterAll(async () => {
    await dispose?.();
    for (const restore of restores) restore();
    _resetDreamTimerForTests();
    closeDatabase();
    resetCtxReduceRegisteredGloballyForTest();
    cleanupTestTempDir(dir);
    for (const [key, value] of Object.entries(oldEnv)) {
        if (value === undefined) delete process.env[key];
        else process.env[key] = value;
    }
});

describe("issue 1147: OpenCode 2 Code Mode results", () => {
    test("a script's structured and plain-text results stay identical; the outer execute result is reminded and keeps its output", async () => {
        const states = deps.channel1StateBySession as Map<string, Channel1State>;
        states.set(SESSION, firingState());
        await run("execute.before", call("execute", "call-cm"));

        const structured = call("lookup", "call-cm", {
            status: "completed",
            result: {
                output: { count: 0, status: "ok" },
                content: [{ type: "text", text: '{"count":0,"status":"ok"}' }],
                metadata: { source: "lookup" },
            },
        });
        const plain = call("read", "call-cm", {
            status: "completed",
            result: { content: [{ type: "text", text: "file contents" }] },
        });
        for (const nested of [structured, plain]) {
            await run("execute.before", call(String(nested.tool), "call-cm"));
            const original = JSON.stringify(nested);
            await run("execute.after", nested);
            expect(JSON.stringify(nested)).toBe(original);
        }
        expect(states.get(SESSION)?.turnDeltaT).toBe(0);

        const outer = call("execute", "call-cm", {
            status: "completed",
            result: {
                output: { output: "done", toolCalls: [] },
                content: [{ type: "text", text: "script output" }],
                metadata: { toolCalls: [] },
            },
        });
        await run("execute.after", outer);
        const result = outer.result as {
            output: unknown;
            content: Array<{ type: string; text: string }>;
            metadata: unknown;
        };
        expect(result.content).toHaveLength(2);
        expect(result.content[1]?.text).toContain(CHANNEL1_SENTINEL);
        expect(result.output).toEqual({ output: "done", toolCalls: [] });
        expect(result.metadata).toEqual({ toolCalls: [] });

        // The outer call's completion forgot its id: a later call that reuses
        // it is model-facing again.
        const laterSession = `${SESSION}-later`;
        states.set(laterSession, firingState());
        const later = call("read", "call-cm", {
            sessionID: laterSession,
            status: "completed",
            result: { content: [{ type: "text", text: "later contents" }] },
        });
        await run("execute.after", later);
        expect((later.result as { content: unknown[] }).content).toHaveLength(2);
    });
});

describe("modelFacingToolText follows what OpenCode 2 sends the model", () => {
    test("a string content is the text, replaced on delivery", () => {
        const result: { content?: unknown; output?: unknown } = { content: "abc", output: 1 };
        const view = modelFacingToolText(result);
        expect(view?.text).toBe("abc");
        expect(view?.deliver("abc+")).toBe(true);
        expect(result).toEqual({ content: "abc+", output: 1 });
    });

    test("a non-empty content array is the text, extended by a new text part", () => {
        const content = [
            { type: "text", text: "a" },
            { type: "file", uri: "x", mime: "image/png" },
        ];
        const result = { content, output: { a: 1 } };
        const view = modelFacingToolText(result);
        expect(view?.text).toBe("a");
        expect(view?.deliver("a+")).toBe(true);
        expect(content.at(-1)).toEqual({ type: "text", text: "+" });
        expect(result.output).toEqual({ a: 1 });
        // A rewrite that does not extend the text cannot be carried.
        expect(modelFacingToolText({ content: [{ type: "text", text: "a" }] })?.deliver("b")).toBe(
            false,
        );
    });

    for (const content of [undefined, []]) {
        test(`with ${content === undefined ? "no" : "an empty"} content array, a string output is the text and is delivered as content`, () => {
            const result: { content?: unknown; output?: unknown } = { content, output: "out" };
            const view = modelFacingToolText(result);
            expect(view?.text).toBe("out");
            expect(view?.deliver("out+")).toBe(true);
            expect(result).toEqual({ content: "out+", output: "out" });
        });
    }

    test("a structured output sent as JSON, or no result, has no text to extend", () => {
        expect(modelFacingToolText({ output: { text: "hello" } })).toBeUndefined();
        expect(modelFacingToolText({ content: { text: "hello" } })).toBeUndefined();
        expect(modelFacingToolText({})).toBeUndefined();
        expect(modelFacingToolText(undefined)).toBeUndefined();
    });
});

describe("issue 1147 follow-up: a reminder counts as fired only when delivered", () => {
    let counter = 0;
    const arm = () => {
        const sessionID = `${SESSION}-delivery-${++counter}`;
        (deps.channel1StateBySession as Map<string, Channel1State>).set(sessionID, firingState());
        return sessionID;
    };

    for (const content of [undefined, []]) {
        test(`a string output with ${content === undefined ? "no" : "an empty"} content array gets the reminder in the content the model sees; output stays`, async () => {
            const sessionID = arm();
            const draft = call("read", `call-out-${counter}`, {
                sessionID,
                status: "completed",
                result: { output: "plain output", ...(content ? { content } : {}) },
            });
            await run("execute.after", draft);
            const result = draft.result as { output: unknown; content?: unknown };
            expect(result.output).toBe("plain output");
            expect(typeof result.content).toBe("string");
            expect(result.content as string).toStartWith("plain output");
            expect(result.content as string).toContain(CHANNEL1_SENTINEL);
            // Counted, and delivered above.
            const states = deps.channel1StateBySession as Map<string, Channel1State>;
            expect(states.get(sessionID)?.turnDeltaT).toBeGreaterThan(0);
        });
    }

    test("a structured output the model gets as JSON is left alone and not counted", async () => {
        const sessionID = arm();
        const draft = call("lookup", "call-structured", {
            sessionID,
            status: "completed",
            result: { output: { text: "structured text", count: 2 } },
        });
        const original = JSON.stringify(draft);
        await run("execute.after", draft);
        expect(JSON.stringify(draft)).toBe(original);
        const states = deps.channel1StateBySession as Map<string, Channel1State>;
        expect(states.get(sessionID)?.turnDeltaT).toBe(0);
    });
});
