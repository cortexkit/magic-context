import { describe, expect, it, test } from "bun:test";
import { createDreamTokenBudget } from "../../features/magic-context/dreamer/token-budget";
import { estimateTokens } from "../../hooks/magic-context/read-session-formatting";
import {
    HiddenAgentStepLimit,
    HiddenChildHook,
    hiddenAgentFor,
    newestUserText,
} from "./hidden-child";
import type { SessionContext } from "./types";

function draft(message: SessionContext["messages"][number]): SessionContext {
    return {
        sessionID: "ses-hidden",
        model: { providerID: "openai", id: "mock-model" },
        agent: "historian",
        messages: [message],
        system: [],
        tools: {},
        options: {},
    };
}

describe("hidden output limit options", () => {
    function setup(maxOutputTokens?: number, prompt = "calibrated", agent = "historian") {
        const hook = new HiddenChildHook();
        const marker = "mc:hidden:output-limit";
        const placeholder = { role: "user", content: [{ type: "text", text: marker }] };
        const candidate = draft(placeholder);
        candidate.model = { providerID: "mock", id: "unknown-output-limit-model" };
        candidate.agent = agent;
        hook.registerAttempt(marker, {
            childSessionId: candidate.sessionID,
            identity: {
                agent,
                kind: agent === "historian" ? "historian" : "dreamer-task",
                system: "calibrated system",
                title: "output limit test",
                directory: "/tmp",
                timeoutMs: 1000,
                maxOutputTokens,
            },
            request: {
                path: { id: candidate.sessionID },
                body: { parts: [{ type: "text", text: prompt }], temperature: 0.25 },
            },
            shaped: false,
        });
        return { hook, candidate, placeholder };
    }

    test("keeps just the host cap when the rewritten prompt leaves room", () => {
        const { hook, candidate } = setup();
        candidate.model.limit = { context: 10_000 };
        candidate.options = { maxTokens: 4096, temperature: 0.9, providerOption: true };
        expect(hook.apply(candidate)).toBe(true);
        expect(candidate.options).toEqual({ maxTokens: 4096, temperature: 0.25 });
    });

    test("configured cap wins without clipping it to the host cap or window", () => {
        const { hook, candidate } = setup(4096);
        candidate.model.limit = { context: 3000 };
        candidate.options = { maxTokens: 2048 };
        expect(hook.apply(candidate)).toBe(true);
        expect(candidate.options).toEqual({
            maxTokens: 4096,
            maxOutputTokens: 4096,
            temperature: 0.25,
        });
    });

    test("does not invent a cap when the host omitted maxTokens", () => {
        const { hook, candidate } = setup();
        candidate.model.limit = { context: 10_000 };
        candidate.options = { maxOutputTokens: 4096, providerOption: true };
        expect(hook.apply(candidate)).toBe(true);
        expect(candidate.options).toEqual({ temperature: 0.25 });
    });

    test("keeps the host cap when the window is unknown", () => {
        const { hook, candidate } = setup();
        candidate.options = { maxTokens: 65_536 };
        expect(hook.apply(candidate)).toBe(true);
        expect(candidate.options).toEqual({ maxTokens: 65_536, temperature: 0.25 });
    });

    test("fits the cap to the shaped system and prompt, then to growing dreamer history", () => {
        const prompt = " context".repeat(5000);
        const { hook, candidate, placeholder } = setup(undefined, prompt, "dreamer");
        candidate.model.limit = { context: 10_000 };
        candidate.options = { maxTokens: 8192 };
        expect(hook.apply(candidate)).toBe(true);
        const promptTokens = estimateTokens(JSON.stringify([{ type: "text", text: prompt }]));
        const systemTokens = estimateTokens("calibrated system");
        const remaining = 9900 - Math.ceil((promptTokens + systemTokens) * 1.15);
        expect(remaining).toBeGreaterThan(1024);
        expect(remaining).toBeLessThan(8192);
        expect(candidate.options.maxTokens).toBe(remaining);

        const next: SessionContext = {
            ...candidate,
            options: { maxTokens: 8192 },
            messages: [
                placeholder,
                { role: "assistant", content: [{ type: "text", text: " history".repeat(9000) }] },
            ],
        };
        expect(hook.apply(next)).toBe(true);
        expect(next.options.maxTokens).toBe(1024);
    });
});

test("documentation proposals share the read-only mapper carrier", () => {
    expect(
        hiddenAgentFor({
            agent: "dreamer-docs",
            kind: "dreamer-task",
            system: "docs",
            timeoutMs: 1000,
            title: "docs",
            directory: "/tmp",
        }),
    ).toBe("dreamer-memory-mapper");
});

describe("newestUserText", () => {
    it("reads a single text part", () => {
        expect(
            newestUserText(
                draft({
                    role: "user",
                    content: [{ type: "text", text: "mc:hidden:marker" }],
                }),
            ),
        ).toBe("mc:hidden:marker");
    });

    it("reads a string body and input_text parts", () => {
        expect(
            newestUserText(
                draft({
                    role: "user",
                    content: "mc:hidden:string",
                } as SessionContext["messages"][number]),
            ),
        ).toBe("mc:hidden:string");
        expect(
            newestUserText(
                draft({
                    role: "user",
                    content: [{ type: "input_text", text: "mc:hidden:input" }, { type: "media" }],
                }),
            ),
        ).toBe("mc:hidden:input");
    });

    it("gives the Curate child only the mutation tools", () => {
        const hook = new HiddenChildHook();
        hook.registerAttempt("mc:hidden:curate", {
            childSessionId: "ses-child",
            identity: {
                parentSessionId: "ses-parent",
                directory: "/tmp",
                agent: "dreamer",
                kind: "dreamer-task",
                system: "sys",
                timeoutMs: 1000,
            },
            request: { body: { parts: [{ type: "text", text: "calibrated" }] } },
            shaped: false,
        });
        const candidate = draft({
            role: "user",
            content: [{ type: "text", text: "mc:hidden:curate" }],
        });
        candidate.sessionID = "ses-child";
        candidate.tools = {
            read: { description: "read", input: {} },
            ctx_memory: { description: "memory", input: {} },
            ctx_memory_list: { description: "list", input: {} },
            ctx_memory_curate: { description: "curate", input: {} },
        };

        expect(hook.apply(candidate)).toBe(true);
        expect(Object.keys(candidate.tools).sort()).toEqual(["ctx_memory", "ctx_memory_curate"]);
    });

    it("matches an attempt after v2 ordinal prefixes", () => {
        const hook = new HiddenChildHook();
        hook.registerChild("ses-child");
        hook.registerAttempt("mc:hidden:marker", {
            childSessionId: "ses-child",
            identity: {
                parentSessionId: "ses-parent",
                directory: "/tmp",
                agent: "historian",
                kind: "historian",
                system: "sys",
                timeoutMs: 1000,
            },
            request: { body: { parts: [{ type: "text", text: "calibrated" }] } },
            shaped: false,
        });
        const shaped = hook.apply({
            ...draft({
                role: "user",
                content: [{ type: "text", text: "§1§ §22§ mc:hidden:marker" }],
            }),
            sessionID: "ses-child",
        });
        expect(shaped).toBe(true);
    });
});

it("keeps accumulated tool results on the second step and releases the session binding", () => {
    const hook = new HiddenChildHook();
    hook.registerAttempt("mc:hidden:loop", {
        childSessionId: "ses-child",
        identity: {
            directory: "/tmp",
            agent: "dreamer",
            kind: "dreamer-task",
            system: "sys",
            timeoutMs: 1000,
            title: "curate",
        },
        request: { body: { parts: [{ type: "text", text: "calibrated" }] } },
        shaped: false,
    });
    const first = {
        ...draft({ role: "user", content: [{ type: "text", text: "mc:hidden:loop" }] }),
        sessionID: "ses-child",
    };
    first.tools = { ctx_memory: { description: "memory", input: {} } };
    expect(hook.apply(first)).toBe(true);
    const result = {
        role: "tool",
        content: [
            { type: "tool-result", name: "ctx_memory", result: { type: "text", value: "proof" } },
        ],
    };
    const next = {
        ...first,
        messages: [
            { role: "user", content: [{ type: "text", text: "mc:hidden:loop" }] },
            { role: "assistant", content: [{ type: "tool-call", name: "ctx_memory" }] },
            result,
        ],
        tools: { ...first.tools, read: { description: "read", input: {} } },
    };
    expect(hook.apply(next)).toBe(true);
    expect(next.messages[0]?.content).toEqual([{ type: "text", text: "calibrated" }]);
    expect(next.messages.at(-1)).toBe(result);
    expect(Object.keys(next.tools)).toEqual(["ctx_memory"]);
    const foreign = {
        ...next,
        messages: [
            { role: "user", content: [{ type: "text", text: "another prompt" }] },
            ...next.messages.slice(1),
        ],
    };
    expect(() => hook.apply(foreign)).toThrow("hidden_prompt_unrecognized");
    hook.releaseAttempt("mc:hidden:loop");
    expect(() => hook.apply(next)).toThrow("hidden_prompt_unrecognized");
});

describe("a file in the history of a budgeted dreamer run", () => {
    // The bytes of a scanned PDF of 2.4 MB, as base64 (3.2 million characters).
    let seed = 1;
    const bytes = Uint8Array.from({ length: 2_400_000 }, () => {
        seed = (seed * 48_271) % 2_147_483_647;
        return seed & 255;
    });
    const data = Buffer.from(bytes).toString("base64");
    const png = Buffer.alloc(300_000, 7);
    Buffer.from("89504e470d0a1a0a0000000d49484452000003e8000001f4", "hex").copy(png);

    for (const { name, content, tokens } of [
        {
            name: "PDF from the read tool",
            content: [
                {
                    type: "tool-result",
                    name: "read",
                    result: {
                        type: "content",
                        value: [
                            { type: "text", text: "PDF read" },
                            {
                                type: "file",
                                uri: `data:application/pdf;base64,${data}`,
                                mime: "application/pdf",
                                name: "scan.pdf",
                            },
                        ],
                    },
                },
            ],
            tokens: 1200,
        },
        {
            name: "PDF attachment",
            content: [
                {
                    type: "media",
                    media: {
                        mediaType: "application/pdf",
                        source: { type: "base64", data, mediaType: "application/pdf" },
                    },
                    filename: "scan.pdf",
                },
            ],
            tokens: 1200,
        },
        {
            name: "picture from the read tool",
            content: [
                {
                    type: "tool-result",
                    name: "read",
                    result: {
                        type: "content",
                        value: [
                            {
                                type: "file",
                                uri: `data:image/png;base64,${png.toString("base64")}`,
                                mime: "image/png",
                                name: "photo.png",
                            },
                        ],
                    },
                },
            ],
            // 1,000 x 500 pixels, as each other count of this picture.
            tokens: 667,
        },
    ]) {
        it(`counts a ${name} as a file, not as text`, () => {
            const hook = new HiddenChildHook();
            const attempt: Parameters<typeof hook.registerAttempt>[1] = {
                childSessionId: "ses-child",
                identity: {
                    directory: "/tmp",
                    agent: "dreamer",
                    kind: "dreamer-task",
                    system: "sys",
                    timeoutMs: 1000,
                    title: "verify",
                },
                request: { body: { parts: [{ type: "text", text: "calibrated" }] } },
                shaped: false,
                budget: createDreamTokenBudget(400_000),
            };
            hook.registerAttempt("mc:hidden:file", attempt);
            const start = { role: "user", content: [{ type: "text", text: "mc:hidden:file" }] };
            const step = (...history: SessionContext["messages"]) => {
                const next = { ...draft(start), sessionID: "ses-child" };
                next.messages = [start, ...history];
                const from = performance.now();
                expect(hook.apply(next)).toBe(true);
                return performance.now() - from;
            };
            step();
            const file = { role: "tool", content };
            const times = [step(file), step(file), step(file)];
            const [before, ...withFile] = attempt.requestTokenEstimates ?? [];
            expect(withFile).toHaveLength(3);
            for (const estimate of withFile) {
                expect(estimate - before!).toBeGreaterThanOrEqual(tokens);
                expect(estimate - before!).toBeLessThan(tokens + 200);
            }
            // As text, each step held the serving thread for more than a second.
            expect(Math.min(...times)).toBeLessThan(200);
            // The request itself keeps the file.
            expect(file.content).toBe(content);
        });
    }
});

it("finalizes a mapper before its cap with its checked history and no further tools", () => {
    const hook = new HiddenChildHook();
    const states: unknown[] = [];
    const attempt = {
        childSessionId: "ses-child",
        identity: {
            directory: "/tmp",
            agent: "dreamer-memory-mapper",
            kind: "dreamer-task" as const,
            system: "sys",
            timeoutMs: 1000,
            metadata: { onBudgetUpdate: (state: unknown) => states.push(state) },
        },
        request: { body: { parts: [{ type: "text", text: "calibrated" }] } },
        shaped: false,
    };
    hook.registerAttempt("mc:hidden:mapper", attempt);
    let candidate = draft({ role: "user", content: [{ type: "text", text: "mc:hidden:mapper" }] });
    for (let step = 1; step <= 58; step++) {
        candidate = {
            ...draft({ role: "user", content: [{ type: "text", text: "mc:hidden:mapper" }] }),
            sessionID: "ses-child",
            tools: { read: { description: "read", input: {} } },
        };
        expect(hook.apply(candidate)).toBe(true);
        if (step < 58) expect(Object.keys(candidate.tools)).toEqual(["read"]);
    }
    expect(Object.keys(candidate.tools)).toEqual([]);
    expect(JSON.stringify(candidate.messages.at(-1))).toContain("no more tool calls");
    expect(states).toContainEqual(expect.objectContaining({ finalizeFired: true }));
});

it("refuses a tool loop that exceeds its task's step budget", () => {
    const hook = new HiddenChildHook();
    const attempt = {
        childSessionId: "ses-child",
        identity: {
            directory: "/tmp",
            agent: "dreamer-retrospective",
            kind: "dreamer-task" as const,
            system: "sys",
            timeoutMs: 1000,
            title: "retrospective",
        },
        request: { body: { parts: [{ type: "text", text: "calibrated" }] } },
        shaped: false,
    };
    hook.registerAttempt("mc:hidden:limit", attempt);
    for (let step = 1; step <= 40; step++) {
        const candidate = {
            ...draft({ role: "user", content: [{ type: "text", text: "mc:hidden:limit" }] }),
            sessionID: "ses-child",
        };
        expect(hook.apply(candidate)).toBe(true);
    }
    const over = {
        ...draft({ role: "user", content: [{ type: "text", text: "mc:hidden:limit" }] }),
        sessionID: "ses-child",
    };
    expect(() => hook.apply(over)).toThrow(HiddenAgentStepLimit);
    expect(attempt.stepLimit).toMatchObject({
        name: "HiddenAgentStepLimit",
        agent: "dreamer-retrospective",
        cap: 40,
    });
});

it("accepts the host's retry of a run on a reused child and sends only that run's rows", () => {
    // A historian child is reused across runs, so its history starts with an earlier run's
    // marker. When the host retries a provider error it runs the context hook again with that
    // whole history; the retry belongs to the current run and must not be refused.
    const hook = new HiddenChildHook();
    const identity = {
        parentSessionId: "ses-parent",
        directory: "/tmp",
        agent: "historian",
        kind: "historian" as const,
        system: "sys",
        timeoutMs: 1000,
    };
    hook.registerAttempt("mc:hidden:second", {
        childSessionId: "ses-child",
        identity,
        request: { body: { parts: [{ type: "text", text: "calibrated second" }] } },
        shaped: false,
    });
    const earlierRun = [
        { role: "user", content: [{ type: "text", text: "mc:hidden:first" }] },
        { role: "assistant", content: [{ type: "text", text: "first summary" }] },
    ] as SessionContext["messages"];
    const marker = {
        role: "user",
        content: [{ type: "text", text: "mc:hidden:second" }],
    } as SessionContext["messages"][number];
    const step = () => ({
        ...draft(marker),
        sessionID: "ses-child",
        messages: [...earlierRun, marker],
    });
    const first = step();
    expect(hook.apply(first)).toBe(true);
    const retry = step();
    expect(hook.apply(retry)).toBe(true);
    expect(retry.messages).toEqual([
        { role: "user", content: [{ type: "text", text: "calibrated second" }] },
    ]);
    // A history that never carried this run's marker is still refused.
    const foreign = { ...step(), messages: [...earlierRun] };
    expect(() => hook.apply(foreign)).toThrow("hidden_prompt_unrecognized");
});
