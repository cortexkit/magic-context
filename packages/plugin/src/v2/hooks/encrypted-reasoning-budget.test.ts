import { expect, test } from "bun:test";
import { oc2ContextFixture } from "./__tests__/oc2-context.fixture";
import type { SessionContext } from "./types";

const execute = /transform scheduler: .*decision=execute/;

async function subagent(seed: number, budget: number, prefixBound = false) {
    const f = await oc2ContextFixture(seed, {
        area: "encrypted-reasoning-budget",
        appVersion: "2.5.1",
        provider: prefixBound ? "anthropic" : "openai",
        model: prefixBound ? "claude-fable-5-2" : "gpt-6.1-sol",
        instructions: false,
        temporal: false,
        configOverrides: { keep_reasoning_tokens: budget },
    });
    f.raw.prepare("UPDATE session_v2 SET parent_id = 'ses-parent' WHERE id = ?").run(f.session);
    return f;
}

type Fixture = Awaited<ReturnType<typeof subagent>>;
type Part = SessionContext["messages"][number]["content"][number];

function addToolStep(f: Fixture, step: number, inputTokens?: number) {
    f.respondWithTool(
        { name: "read", input: { path: `file-${step}` }, output: `Result ${step}.` },
        inputTokens,
    );
    return f.rows.at(-1)!.id;
}

function withReasoning(parts: ReadonlyMap<string, Part>) {
    return (draft: SessionContext) => {
        for (const message of draft.messages) {
            const part =
                message.role === "assistant" && message.id ? parts.get(message.id) : undefined;
            if (part) message.content.unshift(structuredClone(part));
        }
    };
}

function partsOf(draft: SessionContext, type: string) {
    return draft.messages.flatMap(({ content }) => content.filter((part) => part.type === type));
}

for (const [budget, retained] of [
    [10_000, 10],
    [0, 1],
] as const) {
    test(`OpenCode 2 keeps the newest ${retained} of 16 encrypted Responses steps at a ${budget}-token budget`, async () => {
        const f = await subagent(1143 + retained, budget);
        try {
            const reasoning = new Map<string, Part>();
            for (let step = 1; step <= 16; step++) {
                reasoning.set(addToolStep(f, step, step === 16 ? 700_000 : undefined), {
                    type: "reasoning",
                    text: "",
                    providerMetadata: {
                        openai: { itemId: `rs_${step}`, reasoningEncryptedContent: `enc_${step}` },
                    },
                });
                if (step === 15) {
                    const warmup = await f.pass(withReasoning(reasoning));
                    expect(warmup.logs.join("\n")).not.toMatch(execute);
                    expect(partsOf(warmup.draft, "reasoning")).toEqual([...reasoning.values()]);
                }
            }
            const served = await f.pass(withReasoning(reasoning));
            expect(served.logs.join("\n")).toMatch(execute);
            const calls = partsOf(served.draft, "tool-call");
            expect(calls.map((part) => part.id)).toEqual(
                [...reasoning.keys()].map((id) => `call-${id}`),
            );
            const kept = partsOf(served.draft, "reasoning");
            expect(kept).toHaveLength(retained);
            expect(kept).toEqual([...reasoning.values()].slice(-retained));
        } finally {
            await f.cleanup();
        }
    });
}

test("OpenCode 2 preserves prefix-bound Anthropic thinking until an existing rewrite strips it", async () => {
    const f = await subagent(1143, 0, true);
    try {
        const reasoning = new Map<string, Part>();
        for (let step = 1; step <= 3; step++) {
            reasoning.set(addToolStep(f, step), {
                type: "reasoning",
                text: "",
                providerMetadata: { anthropic: { signature: `sig-${step}` } },
            });
        }
        f.user("Review the tool results.", 1000);
        const attach = withReasoning(reasoning);
        const first = await f.pass(attach);
        expect(partsOf(first.draft, "reasoning")).toEqual([...reasoning.values()]);
        const defer = await f.pass(attach);
        expect(defer.bytes).toBe(first.bytes);

        const rewritten = await f.pass((draft) => {
            attach(draft);
            draft.tools.read!.description = "Read a file from the workspace";
        });
        expect(partsOf(rewritten.draft, "reasoning")).toEqual([]);
        expect(partsOf(rewritten.draft, "tool-call")).toEqual(partsOf(first.draft, "tool-call"));
    } finally {
        await f.cleanup();
    }
});
