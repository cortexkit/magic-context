import { afterEach, expect, spyOn, test } from "bun:test";
import { tmpdir } from "node:os";
import { join } from "node:path";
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
import { refusalHistoryDigest } from "../hooks/magic-context/provider-refusal-count";
import { preloadTokenizer } from "../hooks/magic-context/read-session-formatting";
import type { MessageLike } from "../hooks/magic-context/tag-messages";
import { createTransform, type TransformDeps } from "../hooks/magic-context/transform";
import { createTestTempDirFromPath } from "../shared/test-temp-dir";
import { createMessagesTransformHandler } from "./messages-transform";
import { OpenCode1RefusalCounts } from "./provider-refusal-v1";

afterEach(__resetToolDefinitionMeasurements);

const model = { providerID: "anthropic", modelID: "claude-opus-5-5" };
const modelKey = `${model.providerID}/${model.modelID}`;

/**
 * The real OpenCode 1 message wrapper over a subagent session at 20% usage, whose
 * planner drops nothing unless a refusal count applies. One pass is served, its
 * request is refused for its size, and the next pass gets fresh host messages,
 * edited by `edit`. Returns how many `bash` outputs the session has dropped after
 * that pass.
 */
async function refuseThenServe(
    edit: (messages: MessageLike[]) => MessageLike[],
    refuse = true,
): Promise<number> {
    await preloadTokenizer();
    const dir = createTestTempDirFromPath(join(tmpdir(), "refusal-content-"));
    const db = openDatabase(join(dir, "context.db"))!;
    try {
        runMigrations(db);
        const sessionId = "subagent";
        getOrCreateSessionMeta(db, sessionId);
        updateSessionMeta(db, sessionId, { isSubagent: true });
        db.prepare(
            "UPDATE session_meta SET detected_context_limit = 60000, detected_context_limit_model_key = ? WHERE session_id = ?",
        ).run(modelKey, sessionId);
        const transform = createTransform({
            db,
            tagger: createTagger(),
            scheduler: createScheduler({ executeThresholdPercentage: 65 }),
            contextUsageMap: new Map([
                [
                    sessionId,
                    { usage: { inputTokens: 12_000, percentage: 20 }, updatedAt: Date.now() },
                ],
            ]),
            historyRefreshSessions: new Set(),
            pendingMaterializationSessions: new Set(),
            deferredHistoryRefreshSessions: new Set(),
            deferredMaterializationSessions: new Set(),
            lastHeuristicsTurnId: new Map(),
            liveModelBySession: new Map([[sessionId, model]]),
            getModelKey: () => modelKey,
            historianRunnable: false,
            client: {
                session: { get: async () => ({ data: { directory: dir } }) },
            } as unknown as TransformDeps["client"],
            memoryConfig: { enabled: false, injectionBudgetTokens: 1000, autoPromote: false },
        });
        const counts = new OpenCode1RefusalCounts();
        const serve = createMessagesTransformHandler({
            magicContext: { "experimental.chat.messages.transform": transform } as never,
            compactionOff: false,
            providerRefusalCounts: counts,
        });
        counts.recordChatRoute(sessionId, model.providerID, model.modelID, "default");
        recordToolDefinition(
            model.providerID,
            model.modelID,
            "default",
            "bash",
            "Run a build step",
            {},
            sessionId,
        );
        const messages = (): MessageLike[] => [
            {
                info: { id: "user-1", role: "user", sessionID: sessionId },
                parts: [{ type: "text", text: "Investigate the build." }],
            },
            ...Array.from(
                { length: 6 },
                (_, index): MessageLike => ({
                    info: {
                        id: `step-${index}`,
                        role: "assistant",
                        sessionID: sessionId,
                        ...model,
                    },
                    parts: [
                        {
                            type: "tool",
                            tool: "bash",
                            callID: `step-${index}`,
                            state: {
                                status: "completed",
                                input: { command: `step-${index}` },
                                output: `${index}${" the".repeat(8_000)}`,
                            },
                        },
                    ],
                }),
            ),
            {
                info: { id: "user-2", role: "user", sessionID: sessionId },
                parts: [{ type: "text", text: " the".repeat(2_000) }],
            },
        ];
        await serve({}, { messages: messages() } as never);
        counts.captureSessionEnvelope(sessionId, model.providerID, model.modelID, [
            "Build the project.",
        ]);
        if (refuse)
            counts.observeEvent("message.updated", {
                info: {
                    sessionID: sessionId,
                    id: "failed-assistant",
                    role: "assistant",
                    ...model,
                    error: {
                        name: "ContextOverflowError",
                        data: { message: "prompt is too long" },
                    },
                },
            });
        await serve({}, { messages: edit(messages()) } as never);
        return getTagsBySession(db, sessionId).filter(
            (tag) => tag.toolName === "bash" && tag.status === "dropped",
        ).length;
    } finally {
        db.close();
    }
}

const textOf = (message: MessageLike) => message.parts[0] as { text: string };
const stateOf = (message: MessageLike) =>
    (message.parts[0] as { state: Record<string, unknown> }).state;

// A count measures one request. The next pass may use it only if every message of
// that request opens the host's new input unchanged; content counts, not ids or
// lengths. Appending after them is the user sending again.
test.each<[string, (messages: MessageLike[]) => MessageLike[], boolean]>([
    ["unchanged history", (messages) => messages, true],
    [
        "a new prompt appended",
        (messages) => [
            ...messages,
            {
                info: { id: "user-3", role: "user", sessionID: "subagent" },
                parts: [{ type: "text", text: "Continue." }],
            },
        ],
        true,
    ],
    [
        "the newest prompt replaced in place by text of the same length",
        (messages) => {
            const part = textOf(messages.at(-1)!);
            part.text = "x".repeat(part.text.length);
            return messages;
        },
        false,
    ],
    [
        "an older prompt edited",
        (messages) => {
            textOf(messages[0]!).text = "Investigate the tests.";
            return messages;
        },
        false,
    ],
    [
        "a tool result edited",
        (messages) => {
            const state = stateOf(messages[1]!);
            state.output = `9${String(state.output).slice(1)}`;
            return messages;
        },
        false,
    ],
])("OpenCode 1 uses a refused count only for the same request content: %s", async (_, edit, shouldDrop) => {
    expect((await refuseThenServe(edit)) > 0).toBe(shouldDrop);
});

test("an ordinary OpenCode 1 pass never serializes or hashes its history", async () => {
    const serialize = spyOn(refusalHistoryDigest, "serialize");
    const hash = spyOn(refusalHistoryDigest, "hash");
    try {
        expect(await refuseThenServe((messages) => messages, false)).toBe(0);
        expect(serialize).not.toHaveBeenCalled();
        expect(hash).not.toHaveBeenCalled();
        // The same sequence with a refusal digests: the spies would see it.
        expect(await refuseThenServe((messages) => messages)).toBeGreaterThan(0);
        expect(serialize.mock.calls.length).toBeGreaterThan(0);
        expect(hash.mock.calls.length).toBeGreaterThan(0);
    } finally {
        serialize.mockRestore();
        hash.mockRestore();
    }
});

test("an OpenCode 1 pass that fails before sending keeps no raw history", async () => {
    const counts = new OpenCode1RefusalCounts();
    const serve = createMessagesTransformHandler({
        magicContext: {
            "experimental.chat.messages.transform": async () => {
                throw new Error("transform failed");
            },
        } as never,
        compactionOff: false,
        providerRefusalCounts: counts,
    });
    const messages: MessageLike[] = [
        {
            info: { id: "user-1", role: "user", sessionID: "failing" },
            parts: [{ type: "text", text: "Investigate the build." }],
        },
    ];
    await serve({}, { messages } as never).catch(() => undefined);
    expect(counts.latest("failing")).toBeDefined();
    expect(counts.retainsHistorySnapshot("failing")).toBe(false);
});
