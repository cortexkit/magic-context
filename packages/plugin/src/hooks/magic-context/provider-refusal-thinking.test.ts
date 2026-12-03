import { expect, test } from "bun:test";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { runMigrations } from "../../features/magic-context/migrations";
import { createScheduler } from "../../features/magic-context/scheduler";
import { getTagsBySession, updateTagStatus } from "../../features/magic-context/storage";
import { openDatabase } from "../../features/magic-context/storage-db";
import {
    getOrCreateSessionMeta,
    updateSessionMeta,
} from "../../features/magic-context/storage-meta";
import { getMergedReasoningStrippedIds } from "../../features/magic-context/storage-meta-persisted";
import { createTagger } from "../../features/magic-context/tagger";
import {
    __resetToolDefinitionMeasurements,
    recordToolDefinition,
} from "../../features/magic-context/tool-definition-tokens";
import { createMessagesTransformHandler } from "../../plugin/messages-transform";
import { OpenCode1RefusalCounts } from "../../plugin/provider-refusal-v1";
import { createTestTempDirFromPath } from "../../shared/test-temp-dir";
import { preloadTokenizer } from "./read-session-formatting";
import type { MessageLike } from "./tag-messages";
import { createTransform, type TransformDeps } from "./transform";

test("a tokenless size refusal releases the OpenCode subagent's signed thinking hold", async () => {
    await preloadTokenizer();
    const dir = createTestTempDirFromPath(join(tmpdir(), "refusal-thinking-"));
    const db = openDatabase(join(dir, "context.db"))!;
    try {
        runMigrations(db);
        const sessionId = "subagent";
        const model = { providerID: "anthropic", modelID: "claude-opus-5-5" };
        const modelKey = `${model.providerID}/${model.modelID}`;
        getOrCreateSessionMeta(db, sessionId);
        updateSessionMeta(db, sessionId, { isSubagent: true });
        db.prepare(
            "UPDATE session_meta SET detected_context_limit = 60000, detected_context_limit_model_key = ? WHERE session_id = ?",
        ).run(modelKey, sessionId);
        const tagger = createTagger();
        const transform = createTransform({
            db,
            tagger,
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
        const tool = (id: string, name: string, output: string) => ({
            type: "tool",
            tool: name,
            callID: id,
            state: { status: "completed", input: { command: id }, output },
        });
        const messages = (): MessageLike[] => [
            {
                info: { id: "user-1", role: "user", sessionID: sessionId },
                parts: [{ type: "text", text: "Investigate" }],
            },
            {
                info: { id: "old", role: "assistant", sessionID: sessionId },
                parts: [{ type: "text", text: "old note" }],
            },
            {
                info: { id: "user-2", role: "user", sessionID: sessionId },
                parts: [{ type: "text", text: "Analyze deeply" }],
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
                    parts: [tool(`step-${index}`, "bash", `${index}${" the".repeat(8_000)}`)],
                }),
            ),
            {
                info: { id: "thinking", role: "assistant", sessionID: sessionId, ...model },
                parts: [
                    {
                        type: "reasoning",
                        text: " the".repeat(2_200),
                        metadata: { anthropic: { signature: "signed" } },
                    },
                    tool("read", "read", "tiny result"),
                ],
            },
        ];
        await serve({}, { messages: messages() } as never);
        const old = getTagsBySession(db, sessionId).find((tag) => tag.messageId.startsWith("old"));
        expect(old).toBeDefined();
        updateTagStatus(db, sessionId, old!.tagNumber, "dropped");
        tagger.cleanup(sessionId);

        const deferred = { messages: messages() };
        await serve({}, deferred as never);
        counts.captureSessionEnvelope(sessionId, model.providerID, model.modelID, [
            "Build the project.",
        ]);
        const oldParts = (output: typeof deferred) =>
            output.messages.find((m) => m.info.id === "old")?.parts;
        const hasReasoning = (output: typeof deferred) =>
            output.messages.some((m) => m.parts.some((p) => p.type === "reasoning"));
        expect(JSON.stringify(oldParts(deferred))).toContain("[dropped");
        expect(hasReasoning(deferred)).toBe(true);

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
        const recovered = { messages: messages() };
        await serve({}, recovered as never);

        expect(JSON.stringify(oldParts(recovered))).not.toContain("[dropped");
        expect(hasReasoning(recovered)).toBe(false);
        expect(getMergedReasoningStrippedIds(db, sessionId)).toContain("binding_mismatch:thinking");
        expect(
            getTagsBySession(db, sessionId).filter(
                (tag) => tag.toolName === "bash" && tag.status === "dropped",
            ).length,
        ).toBeGreaterThan(0);
    } finally {
        __resetToolDefinitionMeasurements();
        db.close();
    }
});
