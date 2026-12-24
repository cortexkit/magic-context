/// <reference types="bun-types" />
// Which thinking a pass takes out because the provider merges neighbouring
// assistant messages, on OpenCode 1's message shape, where one tool part holds
// both the call and its result. What the provider really receives is worked out
// here with the host's own converter (`ai`, the version OpenCode 1 uses), so
// the expectations do not depend on how Magic Context reads the parts.
import { describe, expect, test } from "bun:test";
import { convertToModelMessages, type UIMessage } from "ai";
import {
    MERGED_REASONING_PARTS_PREFIX,
    readFrozenMergedReasoningParts,
} from "../../features/magic-context/merged-reasoning-decisions";
import {
    findMergedReasoningStripDecisions,
    stripReasoningFromMergedAssistants,
} from "./strip-content";
import type { MessageLike } from "./tag-messages";

type Part = Record<string, unknown>;

const blank = (): Part => ({ type: "text", text: "" });
const thinking = (name: string): Part => ({
    type: "reasoning",
    text: `thinking ${name}`,
    metadata: { anthropic: { signature: `sig-${name}` } },
});
const call = (name: string, state: Part = {}, metadata?: Part): Part => ({
    type: "tool",
    callID: `call-${name}`,
    tool: "read",
    state: { status: "completed", input: { file: name }, output: `output ${name}`, ...state },
    ...(metadata ? { metadata } : {}),
});
const user = (): MessageLike => ({
    info: { id: "u", role: "user" },
    parts: [{ type: "text", text: "Work through the files." }],
});
const assistant = (id: string, parts: Part[], error?: Part): MessageLike =>
    ({ info: { id, role: "assistant", ...(error ? { error } : {}) }, parts }) as MessageLike;
/** Four steps, each with thinking, a line of text and a finished call. */
const loop = (replace: Record<number, Part[]> = {}): MessageLike[] => [
    user(),
    ...[1, 2, 3, 4].map((n) =>
        assistant(
            `s${n}`,
            replace[n] ?? [thinking(`${n}`), { type: "text", text: `step ${n}` }, call(`${n}`)],
        ),
    ),
];

/**
 * The assistant messages Anthropic receives, each as its list of block types.
 * Follows OpenCode v1.18.35: `toModelMessagesEffect` (vendored in
 * __fixtures__/opencode-v1.18.35-to-model-messages.txt), the empty-content
 * filter of its provider transform, and the merge of neighbouring assistant
 * messages in `groupIntoBlocks` (vendored in __fixtures__/anthropic-3.0.111).
 */
async function assistantBlocks(messages: MessageLike[]): Promise<string[][]> {
    const ui = messages.flatMap((message): UIMessage[] => {
        const error = (message.info as { error?: { name: string } }).error;
        if (error && error.name !== "MessageAbortedError") return [];
        const parts = (message.parts as Part[]).flatMap((part): unknown[] => {
            if (part.type === "text") return [part];
            if (part.type === "reasoning")
                return [{ type: "reasoning", text: part.text, providerMetadata: part.metadata }];
            const state = part.state as Part;
            const executed = (part.metadata as Part | undefined)?.providerExecuted;
            return [
                {
                    type: "tool-read",
                    toolCallId: part.callID,
                    input: state.input,
                    ...(state.status === "completed"
                        ? { state: "output-available", output: state.output }
                        : { state: "output-error", errorText: "[Tool execution was interrupted]" }),
                    ...(executed ? { providerExecuted: true } : {}),
                },
            ];
        });
        return [{ id: "m", role: message.info.role, parts } as UIMessage];
    });
    const blocks: string[][] = [];
    let open: string[] | undefined;
    for (const message of await convertToModelMessages(ui)) {
        const content = Array.isArray(message.content) ? message.content : [];
        const sent = content.filter((part) => !(part.type === "text" && part.text === ""));
        if (sent.length === 0) continue;
        if (message.role !== "assistant") {
            open = undefined;
            continue;
        }
        if (!open) blocks.push((open = []));
        open.push(...sent.map((part) => part.type));
    }
    return blocks;
}

/** Anthropic accepts thinking only in front of a merged message's other parts. */
const isAccepted = (blocks: string[][]) =>
    blocks.every((types) => !types.join(" ").replace(/^(reasoning ?)*/, "").includes("reasoning"));
const keptThinking = (messages: MessageLike[]) =>
    messages.flatMap((message) =>
        (message.parts as Part[])
            .filter((part) => part.type === "reasoning")
            .map((part) => String(part.text).replace("thinking ", "")),
    );
async function afterNewChoice(messages: MessageLike[]) {
    const decisions = new Set(findMergedReasoningStripDecisions(messages, "anthropic", new Set()));
    const served = structuredClone(messages);
    stripReasoningFromMergedAssistants(served, "anthropic", { frozenMessageIds: decisions });
    return {
        decisions,
        kept: keptThinking(served),
        accepted: isAccepted(await assistantBlocks(served)),
        acceptedBefore: isAccepted(await assistantBlocks(messages)),
    };
}

describe("OpenCode 1: thinking in a tool loop", () => {
    test("a finished call in every step: nothing is chosen, and the request was valid as it was", async () => {
        const result = await afterNewChoice(loop());
        expect(result.acceptedBefore).toBe(true);
        expect([...result.decisions]).toEqual([]);
        expect(result.kept).toEqual(["1", "2", "3", "4"]);
    });

    for (const [how, parts] of [
        ["replaced by a blank part", [thinking("2"), { type: "text", text: "step 2" }, blank()]],
        ["removed", [thinking("2"), { type: "text", text: "step 2" }]],
    ] as const)
        test(`the call of step 2 ${how}: steps 2 and 3 are neighbours, and exactly the thinking of step 3 goes`, async () => {
            const result = await afterNewChoice(loop({ 2: [...parts] }));
            expect(result.acceptedBefore).toBe(false);
            expect(result.kept).toEqual(["1", "2", "4"]);
            expect(result.accepted).toBe(true);
        });

    test("a dropped call that stays with its arguments still separates the steps", async () => {
        const result = await afterNewChoice(
            loop({ 2: [thinking("2"), call("2", { output: "[dropped §4§]" })] }),
        );
        expect(result.acceptedBefore).toBe(true);
        expect([...result.decisions]).toEqual([]);
    });

    test("a tool the provider ran itself does not separate the steps", async () => {
        const result = await afterNewChoice(
            loop({ 2: [thinking("2"), call("2", {}, { providerExecuted: true })] }),
        );
        expect(result.acceptedBefore).toBe(false);
        expect(result.kept).toEqual(["1", "2", "4"]);
        expect(result.accepted).toBe(true);
    });

    for (const status of ["pending", "running", "error"])
        test(`a call that is ${status} separates the steps: the host sends an error result for it`, async () => {
            const result = await afterNewChoice(
                loop({ 2: [thinking("2"), call("2", { status, output: undefined })] }),
            );
            expect(result.acceptedBefore).toBe(true);
            expect([...result.decisions]).toEqual([]);
        });

    test("a failed answer the host leaves out does not separate its neighbours", async () => {
        const messages = [
            user(),
            assistant("a", [thinking("a"), { type: "text", text: "first" }]),
            assistant("failed", [thinking("failed"), call("failed")], { name: "APIError" }),
            assistant("b", [thinking("b"), { type: "text", text: "second" }]),
        ];
        const result = await afterNewChoice(messages);
        expect(result.acceptedBefore).toBe(false);
        expect(result.kept).toEqual(["a", "failed"]);
        expect(result.accepted).toBe(true);
    });

    test("a step that sends nothing does not cost the next step its thinking", async () => {
        const messages = loop({ 2: [blank(), blank()] });
        messages.splice(
            4,
            0,
            assistant("failed", [thinking("failed"), call("failed")], { name: "APIError" }),
        );
        const result = await afterNewChoice(messages);
        expect(result.acceptedBefore).toBe(true);
        expect([...result.decisions]).toEqual([]);
    });

    test("several thinking parts in one step: only the leading one stays", async () => {
        const result = await afterNewChoice(
            loop({
                2: [thinking("2a"), { type: "text", text: "between" }, thinking("2b"), call("2")],
            }),
        );
        expect(result.kept).toEqual(["1", "2a", "3", "4"]);
        expect(result.accepted).toBe(true);
    });
});

describe("OpenCode 1: choices an older version saved over a tool loop", () => {
    // Older versions took the whole loop for one run, stripped every step after
    // the first and saved only the message ids.
    const savedByOlderVersion = new Set(["s2", "s3"]);
    const interleaved = () =>
        loop({
            3: [thinking("3a"), { type: "text", text: "between" }, thinking("3b"), call("3")],
        });
    const replay = (messages: MessageLike[], ids: ReadonlySet<string>) => {
        const served = structuredClone(messages);
        stripReasoningFromMergedAssistants(served, "anthropic", { frozenMessageIds: ids });
        return served;
    };

    test("a plain id still takes out all thinking of its step, and only of its step", () => {
        const served = replay(interleaved(), savedByOlderVersion);
        expect(keptThinking(served)).toEqual(["1", "4"]);
        expect(served[2].parts[0]).toEqual(blank());
        expect(served[3].parts.slice(0, 3)).toEqual([
            blank(),
            { type: "text", text: "between" },
            blank(),
        ]);
    });

    test("the next rebuilding pass saves the exact parts of that choice, and the bytes stay", () => {
        const before = replay(interleaved(), savedByOlderVersion);
        const saved = new Set([
            ...savedByOlderVersion,
            ...findMergedReasoningStripDecisions(interleaved(), "anthropic", savedByOlderVersion),
        ]);
        expect([...readFrozenMergedReasoningParts(saved)]).toEqual([
            ["s2", [0]],
            ["s3", [0, 2]],
        ]);
        expect(JSON.stringify(replay(interleaved(), saved))).toBe(JSON.stringify(before));
    });

    test("a choice saved with its parts ignores what lies between the messages", () => {
        const exact = new Set([
            "s2",
            `${MERGED_REASONING_PARTS_PREFIX}${JSON.stringify(["s2", [0]])}`,
        ]);
        expect(keptThinking(replay(loop(), exact))).toEqual(["1", "3", "4"]);
        expect(findMergedReasoningStripDecisions(loop(), "anthropic", exact)).toEqual([]);
    });
});
