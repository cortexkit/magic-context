import { afterAll, beforeAll, describe, expect, it, mock } from "bun:test";
import { existsSync, readFileSync } from "node:fs";
import { join } from "node:path";
import {
    getChannel1NudgeState,
    openDatabase,
} from "@magic-context/core/features/magic-context/storage";
import { CHANNEL1_SENTINEL } from "@magic-context/core/hooks/magic-context/ctx-reduce-nudge";
import { __setAsyncProcessProbeForTests } from "@magic-context/core/shared/rpc-utils";
import { cleanupTestTempDir, createTestTempDir } from "@magic-context/core/shared/test-temp-dir";
import { createCodemodeExtension, ExtensionRunner } from "pi-coding-agent-1100";
import {
    clearPiChannel1State,
    getPiChannel1Baseline,
    isNestedPiToolResult,
    OMP_NESTED_TOOL_CALL_ID_PREFIXES,
    setPiChannel1Baseline,
} from "./ctx-reduce-nudge-pi";
import magicContextPiExtension from "./index";
import { resolvePiHarnessDetection } from "./pi-harness-kind";

// Issue 1147: a tool called from inside a script (Pi's Codemode, Oh My Pi's
// eval cells) has its result returned to the script, not the model. The
// ctx_reduce reminder used to be appended to such a result: the reminder never
// reached the model, the script received changed data, and on Pi 1.8 and newer
// the content-only change made Pi drop the result's `structuredContent`, so a
// script expecting an object got a string. Nested results are now left alone
// and not measured; outer results keep every field when the reminder lands.

type Handler = (event: unknown, ctx: unknown) => unknown;

/** The ExtensionAPI surface Magic Context's entry point uses, recording handlers. */
function createRuntime() {
    const handlers = new Map<string, Handler[]>();
    const registered: Array<{ name: string }> = [];
    let active: string[] = [];
    const pi = {
        events: { on: () => () => undefined },
        on: (event: string, handler: Handler) => {
            handlers.set(event, [...(handlers.get(event) ?? []), handler]);
        },
        registerTool: (tool: { name: string }) => {
            registered.push(tool);
        },
        getAllTools: () => registered,
        getActiveTools: () => [...active],
        setActiveTools: (names: string[]) => {
            active = [...names];
        },
        registerFlag: () => undefined,
        registerCommand: () => undefined,
        registerEntryRenderer: () => undefined,
        appendEntry: () => undefined,
        sendMessage: mock((_message: unknown) => undefined),
        sendUserMessage: () => undefined,
    };
    return {
        pi,
        handlers: (event: string) => handlers.get(event) ?? [],
        activateAll: () => {
            active = registered.map((tool) => tool.name);
        },
        async emit(event: string, data: unknown, ctx: unknown) {
            const results: unknown[] = [];
            for (const handler of handlers.get(event) ?? []) results.push(await handler(data, ctx));
            return results;
        },
    };
}

/** A measured tail whose reclaimable share fires the in-turn reminder. */
function firingBaseline() {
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
    };
}

const STRUCTURED = { count: 0, status: "ok" };

function nestedStructuredResult(toolCallId = "outer-call/1") {
    return {
        type: "tool_result",
        toolName: "lookup",
        toolCallId,
        parentToolCallId: "outer-call",
        input: {},
        content: [{ type: "text", text: JSON.stringify(STRUCTURED) }],
        details: { source: "lookup" },
        structuredContent: { ...STRUCTURED },
        isError: false,
    };
}

function outerResult(toolCallId = "toolu_outer") {
    return {
        type: "tool_result",
        toolName: "bash",
        toolCallId,
        input: { command: "ls" },
        content: [{ type: "text", text: "fresh result" }],
        details: { exitCode: 0 },
        isError: false,
    };
}

const runtime = createRuntime();
const sessions: string[] = [];
let dir: string;
let db: NonNullable<ReturnType<typeof openDatabase>>;

const ctxFor = (sessionId: string) => ({
    cwd: dir,
    hasUI: false,
    sessionManager: { getSessionId: () => sessionId, getBranch: () => [] },
    ui: { setStatus: () => undefined, notify: () => undefined },
});

function armedSession(name: string): string {
    const sessionId = `issue-1147-${name}`;
    sessions.push(sessionId);
    setPiChannel1Baseline(sessionId, firingBaseline());
    return sessionId;
}

async function toolResult(sessionId: string, event: unknown) {
    const results = await runtime.emit("tool_result", event, ctxFor(sessionId));
    return results.find((result) => result !== undefined) as
        | {
              content: Array<{ type: string; text?: string }>;
              details?: unknown;
              structuredContent?: unknown;
          }
        | undefined;
}

function reminded(result: Awaited<ReturnType<typeof toolResult>>): boolean {
    return (
        result?.content.some(
            (block) => block.type === "text" && block.text?.includes(CHANNEL1_SENTINEL),
        ) ?? false
    );
}

beforeAll(async () => {
    // The boot's migration guard scans for running Pi processes; show it only
    // this one (see issue-904-ctx-reduce-callable.test.ts for why).
    __setAsyncProcessProbeForTests(async () => {
        const [day, month, date, year, time] = new Date(Date.now() - process.uptime() * 1000)
            .toString()
            .split(" ");
        return `${process.pid} ${process.ppid} ${day} ${month} ${date} ${time} ${year} bun test\n`;
    });
    try {
        await magicContextPiExtension(runtime.pi as never);
    } finally {
        __setAsyncProcessProbeForTests();
    }
    runtime.activateAll();
    dir = createTestTempDir("issue-1147-").dir;
    const opened = openDatabase();
    if (!opened) throw new Error("test store unavailable");
    db = opened;
}, 30_000);

afterAll(async () => {
    await runtime.emit("session_shutdown", {}, ctxFor("issue-1147-shutdown"));
    for (const sessionId of sessions) clearPiChannel1State(sessionId);
    cleanupTestTempDir(dir);
});

describe("issue 1147: a nested tool result is never changed", () => {
    for (const [label, make] of [
        ["structured", () => nestedStructuredResult()],
        [
            "plain-text",
            () => {
                const { structuredContent: _omitted, ...plain } = nestedStructuredResult();
                return plain;
            },
        ],
    ] as const) {
        it(`a nested ${label} result stays byte-identical and leaves the reminder for the next outer result`, async () => {
            const sessionId = armedSession(`nested-${label}`);
            const nudgeBefore = getChannel1NudgeState(db, sessionId);
            const event = make();
            const original = JSON.stringify(event);

            expect(await toolResult(sessionId, event)).toBeUndefined();
            expect(JSON.stringify(event)).toBe(original);
            // Not measured and not consumed: the baseline and the persisted
            // cadence are exactly as before the nested result.
            expect(getPiChannel1Baseline(sessionId)?.turnDeltaT).toBe(0);
            expect(getChannel1NudgeState(db, sessionId)).toEqual(nudgeBefore);

            const outer = await toolResult(sessionId, outerResult());
            expect(reminded(outer)).toBe(true);
        });
    }

    it("an outer structured result keeps structuredContent and details with the reminder appended", async () => {
        const sessionId = armedSession("outer-structured");
        const { parentToolCallId: _parent, ...event } = nestedStructuredResult("toolu_structured");
        const result = await toolResult(sessionId, event);
        expect(reminded(result)).toBe(true);
        expect(result?.content.slice(0, -1)).toEqual(event.content);
        expect(result?.structuredContent).toEqual(STRUCTURED);
        expect(result?.details).toEqual({ source: "lookup" });
    });

    it("a ctx_reduce a script ran still counts as the agent reducing", async () => {
        const sessionId = armedSession("nested-reduce");
        const event = {
            ...nestedStructuredResult(),
            toolName: "ctx_reduce",
        };
        const original = JSON.stringify(event);
        expect(await toolResult(sessionId, event)).toBeUndefined();
        expect(JSON.stringify(event)).toBe(original);
        expect(getPiChannel1Baseline(sessionId)?.reducedSinceRefresh).toBe(true);
    });

    it("a script call's id prefix marks a result nested on Oh My Pi only", async () => {
        // The handler uses the host the extension booted on.
        const { kind } = await resolvePiHarnessDetection();
        const sessionId = armedSession(`prefix-${kind}`);
        const event = {
            ...outerResult("js-read-0b1c2d3e-0000-4000-8000-000000000000"),
            toolName: "read",
        };
        const original = JSON.stringify(event);
        const result = await toolResult(sessionId, event);
        if (kind === "omp") {
            expect(result).toBeUndefined();
            expect(JSON.stringify(event)).toBe(original);
            expect(getPiChannel1Baseline(sessionId)?.turnDeltaT).toBe(0);
        } else {
            expect(reminded(result)).toBe(true);
        }
    });
});

describe("issue 1147: Pi 1.10.0's own runner and Codemode executor", () => {
    const OUTER = "toolu_codemode";

    /**
     * Runs one Codemode script that calls a tool declaring `outputSchema`. The
     * nested result goes through Pi 1.10.0's ExtensionRunner with the given
     * `tool_result` handlers and is merged the way AgentSession._afterToolCall
     * merges it (pi-coding-agent 1.10.0 dist/core/agent-session.js), so the
     * script receives what it would in a real session.
     */
    async function runScript(sessionId: string, handlers: Handler[]) {
        const runner = new ExtensionRunner(
            [
                { path: "issue-1147", handlers: new Map([["tool_result", handlers]]) },
            ] as unknown as ConstructorParameters<typeof ExtensionRunner>[0],
            {} as never,
            dir,
            { getSessionId: () => sessionId } as never,
            {} as never,
        );
        const errors: unknown[] = [];
        runner.onError((error) => errors.push(error));
        let codemode:
            | {
                  execute: (
                      id: string,
                      params: { code: string },
                      signal: AbortSignal | undefined,
                      onUpdate: undefined,
                      ctx: unknown,
                  ) => Promise<{ content: Array<{ type: string; text?: string }> }>;
              }
            | undefined;
        createCodemodeExtension({ models: false })({
            registerTool: (tool: typeof codemode) => {
                codemode = tool;
            },
            on: () => undefined,
            getAllTools: () => [],
            getActiveTools: () => [],
            getPendingNamespaces: () => [],
            getSettings: () => ({}),
            appendEntry: () => undefined,
        } as never);
        if (!codemode) throw new Error("codemode tool not registered");
        const lookup = {
            name: "lookup",
            label: "lookup",
            description: "Return a count and a status.",
            parameters: { type: "object", properties: {} },
            outputSchema: {
                type: "object",
                properties: { count: { type: "number" }, status: { type: "string" } },
                required: ["count", "status"],
            },
        };
        const ctx = {
            tools: [lookup],
            sessionManager: { getSessionId: () => sessionId, getBranch: () => [] },
            executeTool: async (name: string, args: Record<string, unknown>) => {
                const toolCall = {
                    type: "toolCall",
                    id: `${OUTER}/1`,
                    name,
                    arguments: args,
                };
                const result = {
                    content: [{ type: "text", text: JSON.stringify(STRUCTURED) }],
                    details: { source: "lookup" },
                    structuredContent: { ...STRUCTURED },
                };
                const hook = await runner.emitToolResult({
                    type: "tool_result",
                    toolName: name,
                    toolCallId: toolCall.id,
                    parentToolCallId: OUTER,
                    input: args,
                    content: result.content,
                    details: result.details,
                    structuredContent: result.structuredContent,
                    isError: false,
                } as never);
                const merged = hook
                    ? {
                          content: hook.content ?? result.content,
                          details: hook.details,
                          structuredContent: hook.structuredContent,
                      }
                    : result;
                return { toolCall, result: merged, isError: false };
            },
        };
        const output = await codemode.execute(
            OUTER,
            {
                code: "const r = await tools.lookup({});\nreturn [typeof r, [r?.count ?? null, r?.status ?? null]];",
            },
            undefined,
            undefined,
            ctx,
        );
        expect(errors).toEqual([]);
        return output.content.map((block) => block.text ?? "").join("");
    }

    it("control: a content-only change drops structuredContent, so the script gets a string", async () => {
        const sessionId = armedSession("codemode-control");
        const contentOnly: Handler = (event) => ({
            content: [
                ...(event as { content: unknown[] }).content,
                { type: "text", text: "<system-reminder>control</system-reminder>" },
            ],
        });
        const text = await runScript(sessionId, [contentOnly]);
        expect(text).toContain('["string",[null,null]]');
    }, 60_000);

    it("with Magic Context's handler the script gets the declared object", async () => {
        const sessionId = armedSession("codemode-fixed");
        const text = await runScript(sessionId, runtime.handlers("tool_result"));
        expect(text).toContain('["object",[0,"ok"]]');
        expect(getPiChannel1Baseline(sessionId)?.turnDeltaT).toBe(0);
    }, 60_000);
});

describe("issue 1147: where Oh My Pi's nested call ids come from", () => {
    // Up to 18.22.0 Oh My Pi's tool_result event has no parent id, so the id
    // prefixes are the only signal. 19.8.8 also sends the parent id, which
    // isNestedPiToolResult reads on both hosts. Every pinned version must still
    // name script calls with the prefixes; a new pinned version needs this check
    // to pass before release.
    const manifest = JSON.parse(
        readFileSync(join(import.meta.dir, "..", "package.json"), "utf8"),
    ) as { devDependencies: Record<string, string> };
    const aliases = Object.keys(manifest.devDependencies).filter((name) =>
        name.startsWith("omp-coding-agent-"),
    );

    it("covers at least one pinned version", () => {
        expect(aliases.length).toBeGreaterThan(0);
        expect([...OMP_NESTED_TOOL_CALL_ID_PREFIXES]).toEqual(["js-", "prelude-"]);
    });

    for (const alias of aliases) {
        it(`${alias} (${manifest.devDependencies[alias]}) names script calls js-/prelude- and ${alias === "omp-coding-agent-1988" ? "also sends the" : "sends no"} parent id`, () => {
            const root = [
                join(import.meta.dir, "..", "node_modules", alias),
                join(import.meta.dir, "..", "..", "..", "node_modules", alias),
            ].find((candidate) => existsSync(join(candidate, "package.json")));
            if (!root) throw new Error(`${alias} is not installed`);
            const bridge = readFileSync(join(root, "src", "eval", "js", "tool-bridge.ts"), "utf8");
            expect(bridge).toContain(`const toolCallId = \`js-\${name}-\${crypto.randomUUID()}\`;`);
            expect(bridge).toContain(
                `const toolCallId = \`prelude-\${request.name}-\${crypto.randomUUID()}\`;`,
            );
            if (alias === "omp-coding-agent-1988") {
                const wrapper = readFileSync(
                    join(root, "src", "extensibility", "extensions", "wrapper.ts"),
                    "utf8",
                );
                const event = wrapper.slice(wrapper.indexOf('type: "tool_result"'));
                expect(event.slice(0, event.indexOf("input:"))).toContain(
                    "{ parentToolCallId: context.parentToolCallId }",
                );
                return;
            }
            const types = readFileSync(
                join(root, "src", "extensibility", "extensions", "types.ts"),
                "utf8",
            );
            const base = types.slice(
                types.indexOf("interface ToolResultEventBase"),
                types.indexOf("}", types.indexOf("interface ToolResultEventBase")),
            );
            expect(base).toContain("toolCallId: string;");
            expect(base).not.toContain("parentToolCallId");
        });
    }

    it("classifies by host: the prefix counts only on Oh My Pi, parentToolCallId on both", () => {
        expect(isNestedPiToolResult({ toolCallId: "js-read-x" }, "omp")).toBe(true);
        expect(isNestedPiToolResult({ toolCallId: "prelude-x-y" }, "omp")).toBe(true);
        expect(isNestedPiToolResult({ toolCallId: "js-read-x" }, "pi")).toBe(false);
        expect(isNestedPiToolResult({ toolCallId: "toolu_1" }, "omp")).toBe(false);
        expect(
            isNestedPiToolResult({ toolCallId: "toolu_1/1", parentToolCallId: "toolu_1" }, "pi"),
        ).toBe(true);
        expect(isNestedPiToolResult({ toolCallId: "x", parentToolCallId: "" }, "pi")).toBe(false);
    });
});
