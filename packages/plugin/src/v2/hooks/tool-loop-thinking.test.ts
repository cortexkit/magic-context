/// <reference types="bun-types" />
// Which thinking a pass takes out because the provider merges neighbouring
// assistant messages, on OpenCode 2. The host hands over a tool result as a
// message of its own, `adaptPayload` folds it into its call for the shared
// transform, and commit() separates the two again. The tests read the request
// after commit(), so the expected runs come from the host's own messages.
import { beforeAll, describe, expect, test } from "bun:test";
import {
    findMergedReasoningStripDecisions,
    stripReasoningFromMergedAssistants,
} from "../../hooks/magic-context/strip-content";
import {
    ISSUE_905_CONTEXT,
    type Issue905Run,
    runIssue905Session,
} from "./__tests__/issue-905-subagent.fixture";
import { adaptPayload } from "./payload";
import type { SessionContext, V2Message } from "./types";

type Part = Record<string, unknown>;

const thinking = (n: number): Part => ({
    type: "reasoning",
    text: `thinking ${n}`,
    providerMetadata: { anthropic: { signature: `sig-${n}` } },
});
const call = (n: number, extra: Part = {}): Part => ({
    type: "tool-call",
    id: `call-${n}`,
    name: "read",
    input: { file: `${n}` },
    ...extra,
});
const result = (n: number, extra: Part = {}): Part => ({
    type: "tool-result",
    id: `call-${n}`,
    name: "read",
    result: { type: "text", value: `output ${n}` },
    ...extra,
});
const step = (n: number): V2Message[] => [
    {
        id: `s${n}`,
        role: "assistant",
        content: [thinking(n), { type: "text", text: `step ${n}` }, call(n)],
    },
    { role: "tool", content: [result(n)] },
];
/** A task message and four steps, some of them replaced. */
const draftOf = (replace: Record<number, V2Message[]> = {}): SessionContext => ({
    sessionID: "tool-loop",
    model: { providerID: "anthropic", id: "claude-opus-5-5" },
    agent: "build",
    system: [],
    tools: {},
    options: {},
    messages: [
        { id: "u", role: "user", content: [{ type: "text", text: "Work through the files." }] },
        ...[1, 2, 3, 4].flatMap((n) => replace[n] ?? step(n)),
    ],
});

/**
 * The assistant messages Anthropic receives, each as its list of part types.
 * As in OpenCode 2.4.4's `normalizeToolHistory` (packages/ai/src/tool-history.ts),
 * the host adds a result message for a call that has none, unless the provider
 * ran the tool itself.
 */
function assistantBlocks(messages: readonly V2Message[]): string[][] {
    const blocks: string[][] = [];
    let open: string[] | undefined;
    messages.forEach((message, index) => {
        if (message.role !== "assistant") {
            open = undefined;
            return;
        }
        if (!open) blocks.push((open = []));
        open.push(...message.content.map((part) => String(part.type)));
        const unanswered = message.content.some(
            (part) =>
                part.type === "tool-call" &&
                part.providerExecuted !== true &&
                messages[index + 1]?.role !== "tool",
        );
        if (unanswered) open = undefined;
    });
    return blocks;
}
const isAccepted = (messages: readonly V2Message[]) =>
    assistantBlocks(messages).every(
        (types) =>
            !types
                .join(" ")
                .replace(/^(reasoning ?)*/, "")
                .includes("reasoning"),
    );
const keptThinking = (messages: readonly V2Message[]) =>
    messages.flatMap((message) =>
        message.content.filter((part) => part.type === "reasoning").map((part) => part.text),
    );

/** One pass that may choose, with an optional edit by an earlier lane. */
function serve(
    draft: SessionContext,
    edit: (messages: ReturnType<typeof adapted>) => void = () => {},
) {
    const acceptedBefore = isAccepted(draft.messages);
    const projection = adaptPayload(draft);
    edit(projection.messages);
    const decisions = new Set(
        findMergedReasoningStripDecisions(projection.messages, "anthropic", new Set()),
    );
    stripReasoningFromMergedAssistants(projection.messages, "anthropic", {
        frozenMessageIds: decisions,
    });
    projection.commit();
    return {
        acceptedBefore,
        decisions: [...decisions],
        kept: keptThinking(draft.messages),
        accepted: isAccepted(draft.messages),
        messages: draft.messages,
    };
}
const adapted = (draft: SessionContext) => adaptPayload(draft).messages;

describe("OpenCode 2: thinking in a tool loop", () => {
    test("a finished call in every step: nothing is chosen and the request stays as the host made it", () => {
        const original = draftOf().messages;
        const served = serve(draftOf());
        expect(served.acceptedBefore).toBe(true);
        expect(served.decisions).toEqual([]);
        expect(served.messages).toEqual(original);
    });

    for (const [how, dropped] of [
        ["replaced by a blank part", [{ type: "text", text: "" }]],
        ["removed", []],
    ] as const)
        test(`the call of step 2 ${how}: exactly the thinking of step 3 goes`, () => {
            const served = serve(draftOf(), (messages) => {
                messages[2].parts.splice(2, 1, ...dropped);
            });
            expect(served.kept).toEqual(["thinking 1", "thinking 2", "thinking 4"]);
            expect(served.accepted).toBe(true);
        });

    test("a dropped call that stays with its arguments still separates the steps", () => {
        const served = serve(draftOf(), (messages) => {
            // A drop puts an edited copy of the part in place of the original.
            const part = structuredClone(messages[2].parts[2]) as { state: Part };
            part.state.output = "[dropped §4§]";
            messages[2].parts[2] = part;
        });
        expect(served.decisions).toEqual([]);
        expect(served.accepted).toBe(true);
        expect(JSON.stringify(served.messages)).toContain("[dropped §4§]");
    });

    const hosted = (content: Part[]): Record<number, V2Message[]> => ({
        2: [{ id: "s2", role: "assistant", content: [thinking(2), ...content] }],
    });
    const byProvider = { providerExecuted: true };
    for (const [how, content] of [
        ["with its result", [call(2, byProvider), result(2, byProvider)]],
        ["without a result", [call(2, byProvider)]],
    ] as const)
        test(`a tool the provider ran itself, ${how}, does not separate the steps`, () => {
            const served = serve(draftOf(hosted([...content])), (messages) => {
                // Later stages replace part objects by copies.
                messages[2].parts = structuredClone(messages[2].parts);
            });
            expect(served.acceptedBefore).toBe(false);
            expect(served.kept).toEqual(["thinking 1", "thinking 2", "thinking 4"]);
            expect(served.accepted).toBe(true);
        });

    test("a compaction block of the provider stands in front of the next step's thinking", () => {
        const compaction = { type: "compaction", provider: "anthropic", text: "Summary so far." };
        const served = serve(draftOf({ 2: [{ role: "assistant", content: [compaction] }] }));
        expect(served.acceptedBefore).toBe(false);
        expect(served.kept).toEqual(["thinking 1", "thinking 4"]);
        expect(served.accepted).toBe(true);
    });

    test("a call without a result separates the steps: the host adds the missing result", () => {
        const served = serve(draftOf({ 2: [step(2)[0]] }));
        expect(served.acceptedBefore).toBe(true);
        expect(served.decisions).toEqual([]);
        expect(served.kept).toHaveLength(4);
    });

    test("nothing about provider-run tools reaches the parts or the visible message fields", () => {
        const [, , message] = adapted(
            draftOf(hosted([call(2, byProvider), result(2, byProvider)])),
        );
        expect(JSON.stringify(message)).not.toMatch(/provider(Executed|RunCalls)/);
    });
});

/** Steps whose request differs from the one before by more than new messages. */
const rewritingSteps = (run: Issue905Run) =>
    run.passes
        .slice(1)
        .filter((pass, index) => {
            const before = run.passes[index]!.servedMessageDigests;
            return before.some((digest, at) => pass.servedMessageDigests[at] !== digest);
        })
        .map((pass) => pass.step);

// The real OpenCode 2 context hook on a prefix-bound model, in a session of
// long thinking and tiny tool outputs that never asks for a drop.
describe("a session that is almost only its own thinking, with nothing else to remove", () => {
    const onlyThinking = {
        seed: 1202,
        steps: 45,
        heavyShare: 1,
        thinkingScale: 3,
        outputScale: 0.001,
        reduceEvery: 1_000,
    } as const;
    let subagent: Issue905Run;
    let primary: Issue905Run;
    let localCount: Issue905Run;
    let lowThreshold: Issue905Run;
    beforeAll(async () => {
        subagent = await runIssue905Session(onlyThinking);
        primary = await runIssue905Session({ ...onlyThinking, seed: 1203, primary: true });
        localCount = await runIssue905Session({ ...onlyThinking, seed: 1204, reportUsage: false });
        // At the default 65% threshold, rebuilding passes begin well below the
        // force band: from 75% on, recent long thinking no longer holds them.
        lowThreshold = await runIssue905Session({
            ...onlyThinking,
            seed: 1205,
            thinkingScale: 1.5,
            configOverrides: { execute_threshold_tokens: undefined },
        });
    }, 600_000);

    const strips = (run: Issue905Run) =>
        run.passes.filter((pass) => (pass.proactiveStripFroze ?? 0) > 0);

    test("an execute pass below the force band has nothing to do: the served prefix and all thinking stay", () => {
        const idle = lowThreshold.passes.filter(
            (pass) =>
                pass.decision === "execute" &&
                pass.rewriteAllowed === true &&
                pass.usageOfDeclared < 85,
        );
        expect(idle.length).toBeGreaterThanOrEqual(3);
        for (const pass of idle) {
            const before = lowThreshold.passes[pass.step - 2]!;
            expect(pass.servedMessageDigests.slice(0, before.servedMessageDigests.length)).toEqual(
                before.servedMessageDigests,
            );
            expect(pass.served.thinkingBlocks).toBe(before.served.thinkingBlocks + 1);
            expect(pass.proactiveStripFroze).toBeNull();
        }
    });

    test("a subagent loses all thinking once per filled window, in the force band, and no other pass rewrites", () => {
        expect(strips(subagent).map((pass) => pass.step)).toEqual([18, 36]);
        expect(rewritingSteps(subagent)).toEqual([18, 36]);
        for (const pass of strips(subagent)) {
            expect(pass.usageOfDeclared).toBeGreaterThanOrEqual(85);
            expect(pass.usageOfDeclared).toBeLessThan(95);
            expect(pass.served.thinkingBlocks).toBe(0);
            expect(pass.served.total).toBeLessThan(ISSUE_905_CONTEXT * 0.2);
            expect(pass.logs.join("\n")).toMatch(
                /proactive thinking strip: .* cause=tool drops could not reach their target \(usage=8\d\.\d%, kept thinking≈\d{6}\)/,
            );
        }
        for (const pass of subagent.passes)
            expect(pass.served.total).toBeLessThan(ISSUE_905_CONTEXT);
    });

    test("a primary session with one huge turn and no summary to wait for does the same", () => {
        expect(strips(primary).length).toBeGreaterThanOrEqual(2);
        expect(rewritingSteps(primary)).toEqual(strips(primary).map((pass) => pass.step));
        for (const pass of primary.passes)
            expect(pass.served.total).toBeLessThan(ISSUE_905_CONTEXT);
    });

    test("a local count alone does it only from 95%", () => {
        const [first] = strips(localCount);
        const sized = (logs: string[]) =>
            Number(/cause=.*usage=([\d.]+)%/.exec(logs.join("\n"))?.[1]);
        expect(sized(first!.logs)).toBeGreaterThanOrEqual(95);
        const earlier = localCount.passes[first!.step - 2]!;
        expect(earlier.mcPercentage).toBeGreaterThanOrEqual(85);
        expect(earlier.served.thinkingBlocks).toBeGreaterThan(0);
        expect(rewritingSteps(localCount)).toEqual(strips(localCount).map((pass) => pass.step));
    });
});
