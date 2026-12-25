/// <reference types="bun-types" />
// Which thinking a pass takes out because the provider merges neighbouring
// assistant messages, on OpenCode 1's message shape, where one tool part holds
// both the call and its result. What the provider really receives is worked out
// here with the host's own converter (`ai`, the version OpenCode 1 uses), so
// the expectations do not depend on how Magic Context reads the parts.
import { afterEach, describe, expect, spyOn, test } from "bun:test";
import { convertToModelMessages, type UIMessage } from "ai";
import {
    MERGED_REASONING_PARTS_PREFIX,
    readFrozenMergedReasoningParts,
} from "../../features/magic-context/merged-reasoning-decisions";
import { runMigrations } from "../../features/magic-context/migrations";
import { createScheduler } from "../../features/magic-context/scheduler";
import {
    getOrCreateSessionMeta,
    getTagsBySession,
    queuePendingOp,
    updateSessionMeta,
} from "../../features/magic-context/storage";
import { openDatabase } from "../../features/magic-context/storage-db";
import { createTagger } from "../../features/magic-context/tagger";
import * as logger from "../../shared/logger";
import { cleanupTestTempDir, createTestTempDir } from "../../shared/test-temp-dir";
import {
    findMergedReasoningStripDecisions,
    stripReasoningFromMergedAssistants,
} from "./strip-content";
import type { MessageLike } from "./tag-messages";
import { createTransform, type TransformDeps } from "./transform";

type Part = Record<string, unknown>;

const blank = (): Part => ({ type: "text", text: "" });
const thinking = (name: string): Part => ({
    type: "reasoning",
    text: `thinking ${name}`,
    metadata: { anthropic: { signature: `sig-${name}` } },
});
/** How OpenCode 1 stores a thinking block whose text Anthropic keeps back. */
const redacted = (): Part => ({
    type: "reasoning",
    text: "",
    metadata: { anthropic: { redactedData: "opaque" } },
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
            if (part.type !== "tool") return [];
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
    blocks.every(
        (types) =>
            !types
                .join(" ")
                .replace(/^(reasoning ?)*/, "")
                .includes("reasoning"),
    );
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
        // OpenCode 1 also keeps a record of the step's file changes in the message.
        const patch = { type: "patch", hash: "abc", files: ["notes.md"] };
        const messages = loop({ 2: [blank(), blank(), patch] });
        messages.splice(
            4,
            0,
            assistant("failed", [thinking("failed"), call("failed")], { name: "APIError" }),
        );
        const result = await afterNewChoice(messages);
        expect(result.acceptedBefore).toBe(true);
        expect([...result.decisions]).toEqual([]);
    });

    for (const [how, second] of [
        ["two thinking blocks", thinking("2b")],
        ["a thinking block and a redacted one", redacted()],
    ] as const)
        test(`a step that opens with ${how} keeps both`, async () => {
            const result = await afterNewChoice(
                loop({
                    2: [thinking("2a"), second, { type: "text", text: "step 2" }, call("2")],
                }),
            );
            expect(result.acceptedBefore).toBe(true);
            expect([...result.decisions]).toEqual([]);
            expect(result.kept).toHaveLength(5);
        });

    test("neighbours: every block in front of the first text stays, also across messages", async () => {
        const text = (value: string): Part => ({ type: "text", text: value });
        const result = await afterNewChoice([
            user(),
            assistant("a", [thinking("a1"), thinking("a2")]),
            assistant("b", [thinking("b1"), text("first"), thinking("b2")]),
            assistant("c", [thinking("c1"), thinking("c2"), text("second")]),
        ]);
        expect(result.acceptedBefore).toBe(false);
        expect(result.kept).toEqual(["a1", "a2", "b1"]);
        expect(result.accepted).toBe(true);
    });

    test("a message that may not be edited still ends the opening of its run", () => {
        const text = (value: string): Part => ({ type: "text", text: value });
        const first = assistant("a", [thinking("a"), text("first")]);
        const messages = [user(), first, assistant("b", [thinking("b"), text("second")])];
        for (const options of [
            { protectedMessages: new Set([first]) },
            { mutationExemptMessage: first },
        ]) {
            const ids = findMergedReasoningStripDecisions(
                messages,
                "anthropic",
                new Set(),
                options,
            );
            expect(ids).toContain("b");
            expect(ids).not.toContain("a");
        }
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

    test("a plain id of a step that opens with two thinking blocks still keeps only the first", () => {
        const messages = [
            user(),
            assistant("s1", [thinking("1a"), thinking("1b"), { type: "text", text: "one" }]),
        ];
        expect(keptThinking(replay(messages, new Set(["s1"])))).toEqual(["1a"]);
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

describe("OpenCode 1 primary session: a fold that lands a drop", () => {
    let cleanup: (() => void) | undefined;
    afterEach(() => {
        cleanup?.();
        cleanup = undefined;
    });

    test("removing the call between two steps leaves a request Anthropic accepts", async () => {
        const directory = createTestTempDir("tool-loop-fold-").dir;
        const db = openDatabase(`${directory}/context.db`)!;
        cleanup = () => {
            db.close();
            cleanupTestTempDir(directory);
        };
        runMigrations(db);
        const session = "fold-session";
        // This model does not bind thinking to the bytes in front of it, so a
        // fold keeps the thinking it does not have to remove.
        const model = { providerID: "anthropic", modelID: "claude-opus-4-8" };
        getOrCreateSessionMeta(db, session);
        updateSessionMeta(db, session, { systemPromptHash: "before", systemPromptTokens: 500 });
        const transform = createTransform({
            db,
            tagger: createTagger(),
            scheduler: createScheduler({ executeThresholdPercentage: 65 }),
            contextUsageMap: new Map([
                [
                    session,
                    {
                        usage: { percentage: 20, inputTokens: 40_000 },
                        updatedAt: Date.now(),
                        hasUsageTokens: true,
                    },
                ],
            ]),
            historyRefreshSessions: new Set(),
            pendingMaterializationSessions: new Set(),
            deferredHistoryRefreshSessions: new Set(),
            deferredMaterializationSessions: new Set(),
            lastHeuristicsTurnId: new Map(),
            liveModelBySession: new Map([[session, model]]),
            historianRunnable: false,
            client: {
                session: { get: async () => ({ data: { directory } }) },
            } as unknown as TransformDeps["client"],
            memoryConfig: { enabled: false, injectionBudgetTokens: 1000, autoPromote: false },
        });
        const source = (): MessageLike[] => {
            const messages = loop({
                // No thinking of its own and a large input: a drop removes the
                // whole call, which is what stands between steps 2 and 3.
                2: [
                    { type: "text", text: "step 2" },
                    call("2", { input: { file: "x".repeat(4_000) } }),
                ],
            });
            messages.push(
                // The newest three calls are never dropped, nor is the newest tool
                // output up to a set size, so step 2 needs both behind it.
                assistant("s5", [
                    thinking("5"),
                    call("5", { output: `output 5${" word".repeat(25_000)}` }),
                ]),
                assistant("done", [thinking("done"), { type: "text", text: "All read." }]),
                {
                    info: { id: "u2", role: "user" },
                    parts: [{ type: "text", text: "Thanks, go on." }],
                },
            );
            for (const message of messages)
                Object.assign(message.info, {
                    sessionID: session,
                    ...(message.info.role === "assistant" ? model : {}),
                });
            return messages;
        };
        const pass = async () => {
            const lines: string[] = [];
            const spy = spyOn(logger, "sessionLog").mockImplementation((_id, ...rest) => {
                lines.push(rest.map(String).join(" "));
            });
            const output = { messages: source() };
            try {
                await transform({}, output as never);
            } finally {
                spy.mockRestore();
            }
            return {
                lines,
                kept: keptThinking(output.messages),
                accepted: isAccepted(await assistantBlocks(output.messages)),
                calls: JSON.stringify(output.messages).match(/"callID":"call-\d"/g)?.length,
                served: JSON.stringify(output.messages),
            };
        };
        const before = await pass();
        expect(before.kept).toEqual(["1", "3", "4", "5", "done"]);
        expect(before.accepted).toBe(true);

        const dropped = getTagsBySession(db, session).find(
            (tag) => tag.type === "tool" && tag.messageId.includes("call-2"),
        );
        queuePendingOp(db, session, dropped!.tagNumber, "drop", Date.now());
        updateSessionMeta(db, session, { systemPromptHash: "after" });
        const fold = await pass();
        expect(fold.lines.join("\n")).toMatch(/HARD fold decision: .*executed=true/);
        expect(before.calls).toBe(5);
        expect(fold.calls).toBe(4);
        expect(fold.kept).toEqual(["1", "4", "5", "done"]);
        expect(fold.accepted).toBe(true);
        expect(fold.lines.join("\n")).toContain(
            "neighbouring assistant messages: removing 1 thinking part(s) from 1 message(s)",
        );
        expect((await pass()).served).toBe(fold.served);
    });
});
