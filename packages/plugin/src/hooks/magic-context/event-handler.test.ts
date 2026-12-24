import { promptAsyncAndWaitForIdle } from "../../shared/prompt-async-transport";
import { drainNotifications, registerNotificationSink } from "../../shared/rpc-notifications";
import { createTestTempDirFromPath } from "../../shared/test-temp-dir";
/// <reference types="bun-types" />

import { afterEach, beforeEach, describe, expect, it, mock, spyOn } from "bun:test";
import { existsSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { resolveProjectIdentityForSession } from "../../features/magic-context/memory/project-identity";
import { recordMessageFtsRowid } from "../../features/magic-context/message-fts-rowid-map";
import { indexMessagesAfterOrdinal } from "../../features/magic-context/message-index";
import {
    __resetMessageIndexAsyncForTests,
    getMessageIndexQueueHeapStats,
    isMessageIndexSearchable,
    isSessionReconciled,
} from "../../features/magic-context/message-index-async";
import { computeHardCacheExpired, createScheduler } from "../../features/magic-context/scheduler";
import { searchMessageHistory } from "../../features/magic-context/search";
import { recordSessionProjectIdentity } from "../../features/magic-context/session-project-storage";
import {
    seedRetainedSession,
    snapshotSessionRows,
} from "../../features/magic-context/session-retention.fixture";
import {
    applyStrippedPlaceholderDelta,
    closeDatabase,
    getHiddenSeamPlaceholderIds,
    getHistorianFailureState,
    getMaxCompressionDepth,
    getOrCreateSessionMeta,
    getStrippedPlaceholderIds,
    getTagsBySession,
    incrementCompressionDepth,
    incrementHistorianFailure,
    insertTag,
    markSessionCleanupPending,
    openDatabase,
    retryPendingRustSessionCleanupsForProject,
    retryPendingSessionCleanups,
    setStrippedPlaceholderIds,
    updateSessionMeta,
} from "../../features/magic-context/storage";
import {
    appendAutoSearchHintDecision,
    appendNoteNudgeAnchor,
    getAutoSearchHintDecisions,
    getNoteNudgeAnchors,
    getOverflowState,
    getPersistedNoteNudge,
    getThinkingBindingRecoveryTarget,
    recordDetectedContextLimit,
} from "../../features/magic-context/storage-meta-persisted";
import {
    normalizeMaterializeReason,
    recordPendingPiTransformDecision,
    recordPendingTransformDecision,
    schedulePiTransformDecisionResolve,
    __test as transformDecisionLogTest,
} from "../../features/magic-context/transform-decision-log";
import type { ContextUsage } from "../../features/magic-context/types";
import { getWindowReportsPath } from "../../features/magic-context/window-report-ledger";
import { createEventHandler as createPluginEventHandler } from "../../plugin/event";
import {
    forgetUnpublishedAutoSearchNoHint,
    getUnpublishedAutoSearchNoHint,
    rememberUnpublishedAutoSearchNoHint,
} from "../../shared/auto-search-lifecycle";
import {
    clearModelsDevCache,
    refreshModelLimitsFromApi,
    resetAuthRewarmLatchForTest,
} from "../../shared/models-dev-cache";
import { clearWindowGeometryLogForTest } from "../../shared/window-geometry";
import { describeContextLimitChange } from "./context-limit-resolution";
import { createEventHandler } from "./event-handler";
import { resolveContextLimit as resolveLimitForTest } from "./event-resolvers";
import { __ignoredNotificationTest } from "./send-session-notification";
import {
    clearSeededSessionCaches,
    seedSessionCaches,
    sessionCacheBytes,
} from "./tail-hygiene-session-caches.fixture";
import { loadContextUsage } from "./transform-context-state";

// These alert-content units supply idle authorization independently of the harness event hook.
beforeEach(() => __ignoredNotificationTest.setHoldDetector(() => false));

type ContextUsageCacheEntry = {
    usage: ContextUsage;
    updatedAt: number;
    lastResponseTime?: number;
    hasUsageTokens?: boolean;
};

const tempDirs: string[] = [];
const originalXdgDataHome = process.env.XDG_DATA_HOME;

afterEach(() => {
    __ignoredNotificationTest.reset();
    __resetMessageIndexAsyncForTests();
    transformDecisionLogTest.reset();
    closeDatabase();
    clearModelsDevCache();
    clearWindowGeometryLogForTest();
    if (originalXdgDataHome === undefined) delete process.env.XDG_DATA_HOME;
    else process.env.XDG_DATA_HOME = originalXdgDataHome;

    for (const dir of tempDirs) {
        try {
            rmSync(dir, { recursive: true, force: true, maxRetries: 10, retryDelay: 100 });
        } catch {
            /* Ignore EBUSY on Windows */
        }
    }
    tempDirs.length = 0;
});

function makeTempDir(prefix: string): string {
    const dir = createTestTempDirFromPath(join(tmpdir(), prefix));
    tempDirs.push(dir);
    return dir;
}

function useTempDataHome(prefix: string): void {
    process.env.XDG_DATA_HOME = makeTempDir(prefix);
}

function resolveContextLimit(): number {
    // Tests don't specify providerID/modelID in most events, so the real
    // resolveContextLimit falls through to DEFAULT_CONTEXT_LIMIT = 200_000.
    return 200_000;
}

function countIndexedMessages(sessionId: string, messageId: string): number {
    const row = openDatabase()
        .prepare(
            "SELECT COUNT(*) AS count FROM message_history_fts WHERE session_id = ? AND message_id = ?",
        )
        .get(sessionId, messageId) as { count?: number } | null;

    return typeof row?.count === "number" ? row.count : 0;
}

function countSessionMetaRows(sessionId: string): number {
    const row = openDatabase()
        .prepare("SELECT COUNT(*) AS count FROM session_meta WHERE session_id = ?")
        .get(sessionId) as { count?: number } | null;

    return typeof row?.count === "number" ? row.count : 0;
}

function countMessageIndexRows(sessionId: string): number {
    const row = openDatabase()
        .prepare("SELECT COUNT(*) AS count FROM message_history_index WHERE session_id = ?")
        .get(sessionId) as { count?: number } | null;

    return typeof row?.count === "number" ? row.count : 0;
}

function waitForTimers(): Promise<void> {
    return new Promise((resolve) => setTimeout(resolve, 0));
}

function deferred<T = void>(): {
    promise: Promise<T>;
    resolve: (value?: T | PromiseLike<T>) => void;
    reject: (reason?: unknown) => void;
} {
    let resolve!: (value?: T | PromiseLike<T>) => void;
    let reject!: (reason?: unknown) => void;
    const promise = new Promise<T>((res, rej) => {
        resolve = (value) => res(value as T | PromiseLike<T>);
        reject = rej;
    });
    return { promise, resolve, reject };
}

function createDeps(contextUsageMap: Map<string, ContextUsageCacheEntry>) {
    return {
        contextUsageMap,
        compactionHandler: { onCompacted: mock(() => {}) },
        config: {
            cache_ttl: "5m" as string | Record<string, string>,
        },
        tagger: {
            assignTag: mock(() => 0),
            bindTag: mock(() => {}),
            getTag: mock(() => undefined),
            getAssignments: mock(() => new Map()),
            resetCounter: mock(() => {}),
            getCounter: mock(() => 0),
            initFromDb: mock(() => {}),
            cleanup: mock(() => {}),
        },
        db: openDatabase(),
        client: {},
    };
}

function providersClient(limit: number, prompt?: ReturnType<typeof mock>) {
    return {
        config: {
            providers: async () => ({
                data: {
                    providers: [
                        {
                            id: "test-provider",
                            models: {
                                "test-model": { limit: { context: limit } },
                            },
                        },
                    ],
                },
            }),
        },
        session: prompt ? { prompt } : undefined,
    };
}

describe("provider-measured proven floor", () => {
    it("keeps accepted 757872 and 1328370 inputs unscaled and excludes failed usage", async () => {
        useTempDataHome("context-event-measured-floor-");
        const deps = createDeps(new Map());
        const handler = createEventHandler(deps);
        const sessionID = "ses-measured-floor";
        for (const [ordinal, input] of [757_872, 1_328_370].entries()) {
            await handler({
                event: {
                    type: "message.updated",
                    properties: {
                        info: {
                            id: `measured-${ordinal}`,
                            role: "assistant",
                            sessionID,
                            providerID: "cursor",
                            modelID: "grok-4.7",
                            finish: "stop",
                            tokens: { input, cache: { read: 0, write: 0 } },
                        },
                    },
                },
            });
            const meta = getOrCreateSessionMeta(deps.db, sessionID);
            expect(meta.observedSafeInputTokens).toBe(input);
            expect(meta.lastUsageContextLimit).toBe(input);
            expect(meta.lastContextPercentage).toBe(100);
        }
        await handler({
            event: {
                type: "message.updated",
                properties: {
                    info: {
                        id: "measured-2",
                        role: "assistant",
                        sessionID,
                        providerID: "cursor",
                        modelID: "grok-4.7",
                        finish: "error",
                        error: { message: "quota exhausted" },
                        tokens: { input: 8_732_692, cache: { read: 0, write: 0 } },
                    },
                },
            },
        });
        expect(getOrCreateSessionMeta(deps.db, sessionID).observedSafeInputTokens).toBe(1_328_370);
    });
});

// The provider's binding-error body identifies lowered wire-array positions,
// not host message ids, so recovery cannot infer a single offending host row.
const LIVE_BINDING_400_BODY = {
    type: "error",
    error: {
        type: "invalid_request_error",
        message:
            'messages.1.content.0: Invalid `signature` in `thinking` block. The block is bound to a different conversation. Remove the block, or set `thinking.block_binding.prefix_mismatch_behavior` to "drop_block". Content before this block differs from when it was created, first at `messages.0.content.0`.',
    },
    request_id: "req_011CfSakFxfwQ2vmA7q6iK45",
};

describe("createEventHandler", () => {
    for (const [providerID, modelID] of [
        ["google-vertex-anthropic", "claude-sonnet-5-5@20260930"],
        ["amazon-bedrock", "anthropic.claude-opus-5-5-v1:0"],
        ["vertex-eu-anthropic", "claude-fable-5-1"],
        // Fable 5.2 and Mythos 5.1/5.2 return the same binding 400 as Fable 5.1.
        ["anthropic", "claude-fable-5-2"],
        ["amazon-bedrock", "us.anthropic.claude-fable-5-2-v1:0"],
        ["openrouter", "anthropic/claude-fable-5.2"],
        ["anthropic", "claude-mythos-5-1"],
        ["google-vertex-anthropic", "claude-mythos-5-2@20261109"],
    ]) {
        it(`arms binding recovery via ${providerID}/${modelID}`, async () => {
            useTempDataHome("context-event-cloud-binding-");
            const deps = createDeps(new Map());
            const handler = createEventHandler(deps);
            await handler({
                event: {
                    type: "message.updated",
                    properties: {
                        info: {
                            id: "failed-shell",
                            role: "assistant",
                            sessionID: "ses-cloud-binding",
                            providerID,
                            modelID,
                            error: {
                                status: 400,
                                data: { message: JSON.stringify(LIVE_BINDING_400_BODY) },
                            },
                        },
                    },
                },
            });
            expect(getThinkingBindingRecoveryTarget(deps.db, "ses-cloud-binding")).toBe(
                "all_reasoning_bearing_assistants",
            );
        });
    }

    it("observes both user and assistant message events without a transform pass", async () => {
        useTempDataHome("context-event-activity-");
        const deps = createDeps(new Map());
        const handler = createEventHandler(deps);
        await handler({
            event: {
                type: "message.updated",
                properties: {
                    info: {
                        id: "user-1",
                        role: "user",
                        sessionID: "activity-user",
                    },
                },
            },
        });
        await handler({
            event: {
                type: "message.updated",
                properties: {
                    info: {
                        id: "assistant-1",
                        role: "assistant",
                        sessionID: "activity-assistant",
                    },
                },
            },
        });
        const read = (id: string) =>
            deps.db
                .prepare("SELECT value FROM schema_migrations_meta WHERE key = ?")
                .get(`retrospective_activity:${id}`) as { value: string } | undefined;
        expect(Number(read("activity-user")?.value)).toBeGreaterThan(0);
        expect(Number(read("activity-assistant")?.value)).toBeGreaterThan(0);
    });
    it("arms documented Fable 5.1 binding mismatch recovery and ignores other models", async () => {
        useTempDataHome("context-event-thinking-binding-");
        const deps = createDeps(new Map());
        const handler = createEventHandler(deps);
        const error = {
            status: 400,
            error: {
                type: "invalid_request_error",
                message:
                    'messages.4.content.0: Invalid `signature` in `thinking` block. The block is bound to a different conversation. Remove the block, or set `thinking.block_binding.prefix_mismatch_behavior` to "drop_block".',
            },
        };

        await handler({
            event: {
                type: "message.updated",
                properties: {
                    info: {
                        id: "failed-shell",
                        role: "assistant",
                        sessionID: "ses-fable-51",
                        providerID: "anthropic",
                        modelID: "fable-5-1-20260831",
                        error,
                    },
                },
            },
        });
        expect(getThinkingBindingRecoveryTarget(deps.db, "ses-fable-51")).toBe(
            "all_reasoning_bearing_assistants",
        );

        await handler({
            event: {
                type: "message.updated",
                properties: {
                    info: {
                        id: "other-failed-shell",
                        role: "assistant",
                        sessionID: "ses-other-model",
                        providerID: "anthropic",
                        modelID: "fable-5-0",
                        error,
                    },
                },
            },
        });
        expect(getThinkingBindingRecoveryTarget(deps.db, "ses-other-model")).toBeNull();
    });

    it("arms binding recovery for Opus 5.5 from the live 400 body", async () => {
        useTempDataHome("context-event-thinking-binding-opus-");
        const deps = createDeps(new Map());
        const handler = createEventHandler(deps);
        await handler({
            event: {
                type: "message.updated",
                properties: {
                    info: {
                        id: "failed-opus-shell",
                        role: "assistant",
                        sessionID: "ses-opus-55",
                        providerID: "anthropic",
                        modelID: "claude-opus-5-5",
                        error: { status: 400, ...LIVE_BINDING_400_BODY },
                    },
                },
            },
        });
        expect(getThinkingBindingRecoveryTarget(deps.db, "ses-opus-55")).toBe(
            "all_reasoning_bearing_assistants",
        );
    });

    it("never targets a single message from a message_id field the API does not send", async () => {
        useTempDataHome("context-event-thinking-binding-id-");
        const deps = createDeps(new Map());
        const handler = createEventHandler(deps);
        await handler({
            event: {
                type: "message.updated",
                properties: {
                    info: {
                        id: "failed-shell",
                        role: "assistant",
                        sessionID: "ses-fable-id",
                        providerID: "anthropic",
                        modelID: "claude-fable-5-1",
                        error: {
                            status: 400,
                            error: {
                                ...LIVE_BINDING_400_BODY.error,
                                message_id: "assistant-with-bound-block",
                            },
                        },
                    },
                },
            },
        });
        expect(getThinkingBindingRecoveryTarget(deps.db, "ses-fable-id")).toBe(
            "all_reasoning_bearing_assistants",
        );
    });

    it("normalizes transform decision reasons across harnesses", () => {
        expect(normalizeMaterializeReason("opencode", "system_hash", true)).toBe("system_hash");
        expect(normalizeMaterializeReason("opencode", null, true)).toBe("pressure_refold");
        expect(normalizeMaterializeReason("pi", "project_memory_change", true)).toBe(
            "project_memory_epoch",
        );
        expect(normalizeMaterializeReason("pi", "pending_mutations", true)).toBe("max_mutation_id");
        expect(normalizeMaterializeReason("pi", "renderer_upgrade", true)).toBe("upgrade_state");
        expect(normalizeMaterializeReason("pi", "cache_invalid", true)).toBe("cached_m1_missing");
        expect(normalizeMaterializeReason("pi", "drift", true)).toBe("pressure_refold");
        expect(normalizeMaterializeReason("opencode", "comparting", true)).toBeNull();
    });

    it("records pending transform decisions only for busted passes", () => {
        recordPendingTransformDecision("ses-decision", {
            tsMs: 1,
            decision: "defer",
            materialized: false,
            materializeReason: null,
            systemHashPrev: null,
            systemHashNew: null,
            m0ModelKeyPrev: null,
            m0ModelKeyNew: null,
            emergency: false,
            droppedTokens: 0,
            droppedCount: 0,
            inputTokens: 0,
            bustedThisPass: false,
        });
        expect(transformDecisionLogTest.getPending("ses-decision")).toBeUndefined();

        recordPendingTransformDecision("ses-decision", {
            tsMs: 2,
            decision: "execute",
            materialized: true,
            materializeReason: "ttl_idle",
            systemHashPrev: null,
            systemHashNew: null,
            m0ModelKeyPrev: null,
            m0ModelKeyNew: null,
            emergency: false,
            droppedTokens: 0,
            droppedCount: 1,
            inputTokens: 100,
            bustedThisPass: true,
        });
        expect(transformDecisionLogTest.getPending("ses-decision")?.materializeReason).toBe(
            "ttl_idle",
        );

        recordPendingTransformDecision("ses-decision", {
            tsMs: 3,
            decision: "defer",
            materialized: false,
            materializeReason: null,
            systemHashPrev: null,
            systemHashNew: null,
            m0ModelKeyPrev: null,
            m0ModelKeyNew: null,
            emergency: false,
            droppedTokens: 0,
            droppedCount: 0,
            inputTokens: 0,
            bustedThisPass: false,
        });
        expect(transformDecisionLogTest.getPending("ses-decision")).toBeUndefined();
    });

    it("writes a terminal assistant transform decision under the message id", async () => {
        useTempDataHome("context-event-transform-decision-write-");
        const deps = createDeps(new Map());
        const handler = createEventHandler(deps);
        recordPendingTransformDecision("ses-decision-write", {
            tsMs: 123,
            decision: "execute",
            materialized: true,
            materializeReason: "explicit_flush",
            systemHashPrev: null,
            systemHashNew: null,
            m0ModelKeyPrev: null,
            m0ModelKeyNew: null,
            emergency: false,
            droppedTokens: 0,
            droppedCount: 2,
            inputTokens: 1,
            bustedThisPass: true,
        });

        await handler({
            event: {
                type: "message.updated",
                properties: {
                    info: {
                        id: "msg-decision-write",
                        role: "assistant",
                        finish: "stop",
                        sessionID: "ses-decision-write",
                        tokens: { input: 100, cache: { read: 10, write: 5 } },
                    },
                },
            },
        });
        await waitForTimers();

        const row = openDatabase()
            .prepare(
                "SELECT session_id, harness, message_id, decision, materialize_reason, dropped_count, input_tokens FROM transform_decisions WHERE session_id = ?",
            )
            .get("ses-decision-write");
        expect(row).toEqual({
            session_id: "ses-decision-write",
            harness: "opencode",
            message_id: "msg-decision-write",
            decision: "execute",
            materialize_reason: "explicit_flush",
            dropped_count: 2,
            input_tokens: 115,
        });
    });

    it("does not write a transform decision for a defer/cache-hit pass", async () => {
        useTempDataHome("context-event-transform-decision-defer-");
        const handler = createEventHandler(createDeps(new Map()));
        recordPendingTransformDecision("ses-decision-defer", {
            tsMs: 1,
            decision: "defer",
            materialized: false,
            materializeReason: null,
            systemHashPrev: null,
            systemHashNew: null,
            m0ModelKeyPrev: null,
            m0ModelKeyNew: null,
            emergency: false,
            droppedTokens: 0,
            droppedCount: 0,
            inputTokens: 0,
            bustedThisPass: false,
        });

        await handler({
            event: {
                type: "message.updated",
                properties: {
                    info: {
                        id: "msg-decision-defer",
                        role: "assistant",
                        finish: "stop",
                        sessionID: "ses-decision-defer",
                        tokens: { input: 100, cache: { read: 10, write: 0 } },
                    },
                },
            },
        });
        await waitForTimers();

        const row = openDatabase()
            .prepare("SELECT COUNT(*) AS count FROM transform_decisions WHERE session_id = ?")
            .get("ses-decision-defer") as { count: number };
        expect(row.count).toBe(0);
    });

    it("swallows transform decision insert errors", async () => {
        useTempDataHome("context-event-transform-decision-error-");
        const handler = createEventHandler(createDeps(new Map()));
        transformDecisionLogTest.setWriterForTests(() => {
            throw new Error("forced insert failure");
        });
        recordPendingTransformDecision("ses-decision-error", {
            tsMs: 1,
            decision: "execute",
            materialized: false,
            materializeReason: null,
            emergency: true,
            droppedTokens: 0,
            droppedCount: 1,
            inputTokens: 0,
            bustedThisPass: true,
        });

        await handler({
            event: {
                type: "message.updated",
                properties: {
                    info: {
                        id: "msg-decision-error",
                        role: "assistant",
                        finish: "stop",
                        sessionID: "ses-decision-error",
                        tokens: { input: 1, cache: { read: 0, write: 0 } },
                    },
                },
            },
        });
        await waitForTimers();

        expect(transformDecisionLogTest.getPending("ses-decision-error")).toBeUndefined();
    });

    it("resolves a Pi transform decision on the next pass using SessionEntry ids", async () => {
        useTempDataHome("context-event-transform-decision-pi-");
        const db = openDatabase();
        recordPendingPiTransformDecision(
            "ses-pi-decision",
            {
                tsMs: 1,
                decision: "execute",
                materialized: true,
                materializeReason: "pressure_refold",
                systemHashPrev: null,
                systemHashNew: null,
                m0ModelKeyPrev: null,
                m0ModelKeyNew: null,
                emergency: false,
                droppedTokens: 0,
                droppedCount: 3,
                inputTokens: 456,
                bustedThisPass: true,
            },
            "entry-before",
        );

        schedulePiTransformDecisionResolve({
            db,
            sessionId: "ses-pi-decision",
            branchEntries: [
                { id: "entry-user", type: "message", message: { role: "user" } },
                { id: "entry-before", type: "message", message: { role: "assistant" } },
                { id: "entry-after", type: "message", message: { role: "assistant" } },
            ],
        });
        await waitForTimers();

        const row = db
            .prepare(
                "SELECT harness, message_id, materialize_reason, dropped_count, input_tokens FROM transform_decisions WHERE session_id = ?",
            )
            .get("ses-pi-decision");
        expect(row).toEqual({
            harness: "pi",
            message_id: "entry-after",
            materialize_reason: "pressure_refold",
            dropped_count: 3,
            input_tokens: 456,
        });
    });

    it("keeps root sessions out of reduced mode", async () => {
        useTempDataHome("context-event-root-session-");
        const handler = createEventHandler(createDeps(new Map()));

        await handler({
            event: {
                type: "session.created",
                properties: { info: { id: "ses-root", parentID: "" } },
            },
        });

        expect(getOrCreateSessionMeta(openDatabase(), "ses-root").isSubagent).toBe(false);
    });

    it("binds host-created children without a transform and does not bind directoryless events", async () => {
        useTempDataHome("context-event-binding-");
        const handler = createEventHandler(createDeps(new Map()));
        const directory = createTestTempDirFromPath(join(tmpdir(), "context-child-project-"));
        tempDirs.push(directory);
        for (const [id, parentID] of [
            ["ses-parent", ""],
            ["ses-child", "ses-parent"],
        ]) {
            await handler({
                event: {
                    type: "session.created",
                    properties: { info: { id, parentID, directory } },
                },
            });
        }
        await handler({
            event: {
                type: "session.created",
                properties: { info: { id: "ses-no-dir", parentID: "ses-parent" } },
            },
        });
        const rows = openDatabase()
            .prepare("SELECT session_id, project_path FROM session_projects ORDER BY session_id")
            .all() as Array<{ session_id: string; project_path: string }>;
        const identity = resolveProjectIdentityForSession(directory);
        expect(rows).toEqual([
            { session_id: "ses-child", project_path: identity },
            { session_id: "ses-parent", project_path: identity },
        ]);
    });

    it("marks child sessions as subagents", async () => {
        useTempDataHome("context-event-created-");
        const handler = createEventHandler(createDeps(new Map()));

        await handler({
            event: {
                type: "session.created",
                properties: { info: { id: "ses-child", parentID: "ses-parent" } },
            },
        });

        expect(getOrCreateSessionMeta(openDatabase(), "ses-child").isSubagent).toBe(true);
    });

    it("flags our own hidden children by the magic-context- title prefix", async () => {
        useTempDataHome("context-event-internal-child-");
        const internalChildSessions = new Set<string>();
        const handler = createEventHandler({
            ...createDeps(new Map()),
            internalChildSessions,
        });

        // A Magic Context child (historian, Dreamer, or migration title).
        await handler({
            event: {
                type: "session.created",
                properties: {
                    info: {
                        id: "ses-hist",
                        parentID: "ses-parent",
                        title: "magic-context-compartment",
                    },
                },
            },
        });
        // A generic OpenCode subagent (task() child) — NOT ours.
        await handler({
            event: {
                type: "session.created",
                properties: {
                    info: { id: "ses-task", parentID: "ses-parent", title: "Explore the codebase" },
                },
            },
        });
        // A root session — never flagged.
        await handler({
            event: {
                type: "session.created",
                properties: {
                    info: { id: "ses-root2", parentID: "", title: "magic-context-compartment" },
                },
            },
        });

        expect(internalChildSessions.has("ses-hist")).toBe(true);
        expect(internalChildSessions.has("ses-task")).toBe(false);
        // parentID empty → not a child, never flagged even with our title.
        expect(internalChildSessions.has("ses-root2")).toBe(false);
    });

    it("tracks assistant token usage and updates lastResponseTime", async () => {
        useTempDataHome("context-event-message-updated-");
        const contextUsageMap = new Map<string, ContextUsageCacheEntry>();
        const handler = createEventHandler(createDeps(contextUsageMap));
        const before = Date.now();

        await handler({
            event: {
                type: "message.updated",
                properties: {
                    info: {
                        role: "assistant",
                        finish: "stop",
                        sessionID: "ses-usage",
                        tokens: {
                            input: 120_000,
                            output: 900,
                            reasoning: 0,
                            cache: { read: 15_000, write: 0 },
                        },
                    },
                },
            },
        });

        const usageEntry = contextUsageMap.get("ses-usage");
        const expectedPercentage = ((120_000 + 15_000) / resolveContextLimit()) * 100;
        expect(usageEntry?.usage.inputTokens).toBe(135_000);
        expect(usageEntry?.usage.percentage).toBeCloseTo(expectedPercentage, 5);
        expect(usageEntry?.hasUsageTokens).toBe(true);
        expect(usageEntry?.lastResponseTime).toBeGreaterThanOrEqual(before);
        expect(
            getOrCreateSessionMeta(openDatabase(), "ses-usage").lastResponseTime,
        ).toBeGreaterThanOrEqual(before);
        expect(getOrCreateSessionMeta(openDatabase(), "ses-usage").observedSafeInputTokens).toBe(
            135_000,
        );
    });

    it("counts provider usage beyond a catalog window as pressure on every reading", async () => {
        useTempDataHome("context-event-above-window-usage-");
        await refreshModelLimitsFromApi({
            config: {
                providers: async () => ({
                    data: {
                        providers: [
                            {
                                id: "test-provider",
                                models: {
                                    "test-model": {
                                        limit: { context: 272_000, output: 32_000 },
                                    },
                                },
                            },
                        ],
                    },
                }),
            },
        });
        const contextUsageMap = new Map<string, ContextUsageCacheEntry>();
        const deps = createDeps(contextUsageMap);
        const handler = createEventHandler(deps);
        const reading = (input: number, read: number) =>
            handler({
                event: {
                    type: "message.updated",
                    properties: {
                        info: {
                            role: "assistant",
                            finish: "stop",
                            sessionID: "ses-impossible-usage",
                            providerID: "test-provider",
                            modelID: "test-model",
                            tokens: { input, cache: { read, write: 0 } },
                        },
                    },
                },
            });

        await reading(147_839, 0);
        recordDetectedContextLimit(deps.db, "ses-impossible-usage", 200_000);
        await reading(291_680, 8_320);

        // Catalog metadata can be disproved by an accepted request. This 300K
        // request raises the usable input limit to 300K while its usage is still
        // counted as pressure, not discarded as impossible.
        let meta = getOrCreateSessionMeta(deps.db, "ses-impossible-usage");
        expect(meta.lastInputTokens).toBe(300_000);
        expect(meta.lastUsageContextLimit).toBe(300_000);
        expect(meta.lastContextPercentage).toBe(100);
        expect(contextUsageMap.get("ses-impossible-usage")?.usage.inputTokens).toBe(300_000);
        // The limit learned from an earlier overflow error is disproved by the
        // accepted request and cleared.
        expect(getOverflowState(deps.db, "ses-impossible-usage").detectedContextLimit).toBe(0);
        expect(meta.observedSafeInputTokens).toBe(300_000);

        // After the accepted 300K input raises the usable limit, accepted 310K
        // input is also counted as pressure.
        await reading(310_000, 0);
        meta = getOrCreateSessionMeta(deps.db, "ses-impossible-usage");
        expect(meta.lastInputTokens).toBe(310_000);
        expect(meta.lastContextPercentage).toBe(100);
        expect(contextUsageMap.get("ses-impossible-usage")?.usage.percentage).toBe(100);
    });

    it("clears a stale unkeyed detected limit on the first successful event after restart", async () => {
        useTempDataHome("context-event-stale-detected-restart-");
        const sessionId = "ses-stale-detected-restart";
        recordDetectedContextLimit(openDatabase(), sessionId, 131_232);
        closeDatabase();

        const contextUsageMap = new Map<string, ContextUsageCacheEntry>();
        const prompt = mock(async () => ({}));
        const deps = createDeps(contextUsageMap);
        deps.client = {
            config: { providers: async () => ({ data: { providers: [] } }) },
            session: { prompt },
        };
        const handler = createEventHandler(deps);

        await handler({
            event: {
                type: "message.updated",
                properties: {
                    info: {
                        role: "assistant",
                        finish: "stop",
                        sessionID: sessionId,
                        providerID: "ninfer",
                        modelID: "qwen3.8-27b-nvfp4",
                        tokens: { input: 148_241, cache: { read: 0, write: 0 } },
                    },
                },
            },
        });

        expect(getOverflowState(deps.db, sessionId).detectedContextLimit).toBe(0);
        const meta = getOrCreateSessionMeta(deps.db, sessionId);
        expect(meta.lastUsageContextLimit).toBe(200_000);
        expect(meta.lastContextPercentage).toBeCloseTo((148_241 / 200_000) * 100, 10);
        expect(prompt).not.toHaveBeenCalled();

        await handler({
            event: {
                type: "session.error",
                properties: {
                    sessionID: sessionId,
                    error: "This model's maximum context length is 131232 tokens.",
                },
            },
        });

        expect(getOverflowState(deps.db, sessionId, "ninfer/qwen3.8-27b-nvfp4")).toMatchObject({
            detectedContextLimit: 131_232,
            detectedContextLimitModelKey: "ninfer/qwen3.8-27b-nvfp4",
        });
    });

    it("recovers silently when a cache-regressed context limit is fixed by refresh", async () => {
        useTempDataHome("context-event-cache-regression-recovered-");
        const contextUsageMap = new Map<string, ContextUsageCacheEntry>();
        await refreshModelLimitsFromApi(providersClient(100_000));
        const deps = createDeps(contextUsageMap);
        deps.client = providersClient(100_000);
        const handler = createEventHandler(deps);

        await handler({
            event: {
                type: "message.updated",
                properties: {
                    info: {
                        role: "assistant",
                        finish: "stop",
                        sessionID: "ses-regression-recovered",
                        providerID: "test-provider",
                        modelID: "test-model",
                        tokens: { input: 80_000, cache: { read: 0, write: 0 } },
                    },
                },
            },
        });
        // Regress to a smaller (wrong) but still SANE limit — a sub-20k value is
        // now rejected outright by the limit resolver's sanity floor, so the
        // regression scenario must use a value inside [20k, 3M].
        await refreshModelLimitsFromApi(providersClient(30_000));

        await handler({
            event: {
                type: "message.updated",
                properties: {
                    info: {
                        role: "assistant",
                        finish: "stop",
                        sessionID: "ses-regression-recovered",
                        providerID: "test-provider",
                        modelID: "test-model",
                        tokens: { input: 90_000, cache: { read: 0, write: 0 } },
                    },
                },
            },
        });

        const meta = getOrCreateSessionMeta(openDatabase(), "ses-regression-recovered");
        expect(meta.lastContextPercentage).toBe(90);
        expect(meta.observedSafeInputTokens).toBe(90_000);
        expect(meta.cacheAlertSent).toBe(false);
        expect(contextUsageMap.get("ses-regression-recovered")?.usage.percentage).toBe(90);
    });

    it("alerts once when a cache-regressed context limit stays wrong after refresh", async () => {
        useTempDataHome("context-event-cache-regression-alert-");
        const contextUsageMap = new Map<string, ContextUsageCacheEntry>();
        await refreshModelLimitsFromApi(providersClient(100_000));
        const prompt = mock(async () => ({}));
        const deps = createDeps(contextUsageMap);
        // A wrong-but-still-SANE small limit (30k): sub-20k values are now rejected
        // by the resolver's sanity floor, so the "stays wrong after refresh"
        // scenario uses a limit inside [20k, 3M] that is still smaller than the
        // tokens the model successfully accepted.
        deps.client = providersClient(30_000, prompt);
        const handler = createEventHandler(deps);

        await handler({
            event: {
                type: "message.updated",
                properties: {
                    info: {
                        role: "assistant",
                        finish: "stop",
                        sessionID: "ses-regression-alert",
                        providerID: "test-provider",
                        modelID: "test-model",
                        tokens: { input: 80_000, cache: { read: 0, write: 0 } },
                    },
                },
            },
        });
        await refreshModelLimitsFromApi(providersClient(30_000));

        for (const inputTokens of [90_000, 120_000]) {
            await handler({
                event: {
                    type: "message.updated",
                    properties: {
                        info: {
                            role: "assistant",
                            finish: "stop",
                            sessionID: "ses-regression-alert",
                            providerID: "test-provider",
                            modelID: "test-model",
                            tokens: { input: inputTokens, cache: { read: 0, write: 0 } },
                        },
                    },
                },
            });
        }

        const meta = getOrCreateSessionMeta(openDatabase(), "ses-regression-alert");
        expect(meta.cacheAlertSent).toBe(true);
        expect(meta.lastContextPercentage).toBe(100);
        expect(meta.lastUsageContextLimit).toBe(120_000);
        expect(prompt).not.toHaveBeenCalled();
        const notices = drainNotifications(0, "ses-regression-alert");
        expect(notices).toHaveLength(1);
        const text = String(notices[0].payload.message);
        expect(text).toContain("OpenCode's catalog reports a context limit of 30,000 tokens");
        expect(text).toContain("this session has sent 90,000 tokens successfully");
        expect(text).toContain("larger proven value for its pressure math");
        expect(text).toContain("provider.<provider-id>.models.<model-id>.limit.context");
        expect(text).not.toContain("Restart OpenCode");
    });

    it("delivers the cache alert over RPC even when the prompt transport is unavailable", async () => {
        useTempDataHome("context-event-cache-regression-alert-failed-");
        const contextUsageMap = new Map<string, ContextUsageCacheEntry>();
        await refreshModelLimitsFromApi(providersClient(100_000));
        const prompt = mock(async () => {
            throw new Error("notification transport down");
        });
        const deps = createDeps(contextUsageMap);
        deps.client = providersClient(30_000, prompt);
        const handler = createEventHandler(deps);

        await handler({
            event: {
                type: "message.updated",
                properties: {
                    info: {
                        role: "assistant",
                        finish: "stop",
                        sessionID: "ses-regression-alert-failed",
                        providerID: "test-provider",
                        modelID: "test-model",
                        tokens: { input: 80_000, cache: { read: 0, write: 0 } },
                    },
                },
            },
        });
        await refreshModelLimitsFromApi(providersClient(30_000));

        await handler({
            event: {
                type: "message.updated",
                properties: {
                    info: {
                        role: "assistant",
                        finish: "stop",
                        sessionID: "ses-regression-alert-failed",
                        providerID: "test-provider",
                        modelID: "test-model",
                        tokens: { input: 90_000, cache: { read: 0, write: 0 } },
                    },
                },
            },
        });

        const meta = getOrCreateSessionMeta(openDatabase(), "ses-regression-alert-failed");
        expect(prompt).not.toHaveBeenCalled();
        expect(meta.cacheAlertSent).toBe(true);
        expect(drainNotifications(0, "ses-regression-alert-failed")).toHaveLength(1);
    });

    it("refreshes ttl for tokenless assistant updates when prior usage exists", async () => {
        useTempDataHome("context-event-partial-update-");
        const preservedUpdatedAt = Date.now();
        const contextUsageMap = new Map<string, { usage: ContextUsage; updatedAt: number }>([
            [
                "ses-partial",
                { usage: { percentage: 61, inputTokens: 122_000 }, updatedAt: preservedUpdatedAt },
            ],
        ]);
        const deps = createDeps(contextUsageMap);
        updateSessionMeta(deps.db, "ses-partial", {
            lastResponseTime: 5_000,
            cacheTtl: "1m",
            lastContextPercentage: 61,
            lastInputTokens: 122_000,
        });
        deps.config.cache_ttl = { default: "5m", "openai/gpt-4o": "1m" };
        const handler = createEventHandler(deps);

        await handler({
            event: {
                type: "message.updated",
                properties: {
                    info: {
                        role: "assistant",
                        sessionID: "ses-partial",
                        modelID: "gpt-4o",
                    },
                },
            },
        });

        const meta = getOrCreateSessionMeta(openDatabase(), "ses-partial");
        expect(meta.cacheTtl).toBe("1m");
        expect(meta.lastContextPercentage).toBe(61);
        expect(meta.lastInputTokens).toBe(122_000);
        expect(contextUsageMap.get("ses-partial")).toEqual({
            usage: { percentage: 61, inputTokens: 122_000 },
            updatedAt: preservedUpdatedAt,
        });
    });

    // Issue 545. OpenCode creates the assistant message for a new request, with
    // zero tokens, before it runs that request's transform; a request the
    // provider refuses (a spent quota) also ends with zero tokens. Neither is a
    // served response, so neither may move the idle clock: after a long idle the
    // transform must still see the cache as expired and apply queued drops.
    it("keeps last_response_time for tokenless assistant updates, including errors", async () => {
        useTempDataHome("context-event-tokenless-clock-");
        const contextUsageMap = new Map<string, { usage: ContextUsage; updatedAt: number }>([
            ["ses-idle", { usage: { percentage: 20, inputTokens: 40_000 }, updatedAt: Date.now() }],
        ]);
        const deps = createDeps(contextUsageMap);
        updateSessionMeta(deps.db, "ses-idle", {
            lastResponseTime: 5_000,
            lastContextPercentage: 20,
            lastInputTokens: 40_000,
        });
        const handler = createEventHandler(deps);

        await handler({
            event: {
                type: "message.updated",
                properties: {
                    info: {
                        role: "assistant",
                        id: "msg_shell",
                        sessionID: "ses-idle",
                        tokens: { input: 0, output: 0, reasoning: 0, cache: { read: 0, write: 0 } },
                    },
                },
            },
        });
        await handler({
            event: {
                type: "message.updated",
                properties: {
                    info: {
                        role: "assistant",
                        id: "msg_refused",
                        sessionID: "ses-idle",
                        finish: "error",
                        error: {
                            name: "APIError",
                            data: { message: "Your credit balance is too low to access the API." },
                        },
                        tokens: { input: 0, output: 0, reasoning: 0, cache: { read: 0, write: 0 } },
                    },
                },
            },
        });

        expect(getOrCreateSessionMeta(openDatabase(), "ses-idle").lastResponseTime).toBe(5_000);
    });

    it("expires once after switching to usage-less completed replies, but not on shells or failures", async () => {
        useTempDataHome("context-event-no-usage-completion-");
        const deps = createDeps(new Map());
        const handler = createEventHandler(deps);
        const sessionID = "ses-no-usage-switch";
        const now = Date.now();
        const previous = now - 2 * 3_600_000;
        const emit = (info: Record<string, unknown>) =>
            handler({
                event: {
                    type: "message.updated",
                    properties: {
                        info: {
                            role: "assistant",
                            sessionID,
                            providerID: "test-provider",
                            modelID: "usage-less",
                            ...info,
                        },
                    },
                },
            });
        await emit({
            id: "msg_01",
            modelID: "usage-bearing",
            finish: "stop",
            time: { completed: previous },
            tokens: { input: 1_000 },
        });
        // Age the persisted response clock, as a resumed session's idle gap would.
        updateSessionMeta(deps.db, sessionID, { cacheTtl: "1h", lastResponseTime: previous });
        deps.contextUsageMap.clear();
        for (const info of [
            { id: "msg_02", tokens: { input: 0 }, time: { created: now } },
            {
                id: "msg_03",
                finish: "error",
                time: { completed: now },
                error: { name: "APIError" },
            },
            {
                id: "msg_04",
                finish: "stop",
                time: { completed: now },
                error: { name: "MessageAbortedError" },
            },
        ])
            await emit(info);
        // The idle clock decides whether the provider cache counts as expired.
        const expired = (at: number) => {
            const meta = getOrCreateSessionMeta(deps.db, sessionID);
            return computeHardCacheExpired(meta.cacheTtl, meta.lastResponseTime, at);
        };
        expect(getOrCreateSessionMeta(deps.db, sessionID).lastResponseTime).toBe(previous);
        expect(expired(now)).toBe(true);
        await emit({ id: "msg_05", finish: "stop", time: { completed: now } });
        expect(getOrCreateSessionMeta(deps.db, sessionID).lastResponseTime).toBe(now);
        expect(getOrCreateSessionMeta(deps.db, sessionID).lastInputTokens).toBe(1_000);
        expect(expired(now + 1_000)).toBe(false);
        await emit({
            id: "msg_06",
            finish: "stop",
            time: { completed: now + 2_000 },
            tokens: { input: 0 },
        });
        expect(expired(now + 3_000)).toBe(false);
        await emit({
            id: "msg_01",
            modelID: "usage-bearing",
            finish: "stop",
            time: { completed: previous },
            tokens: { input: 1_000 },
        });
        expect(getOrCreateSessionMeta(deps.db, sessionID).lastResponseTime).toBe(now + 2_000);
    });

    it("ignores tokenless assistant updates when no prior usage exists", async () => {
        useTempDataHome("context-event-no-finish-");
        const handler = createEventHandler(createDeps(new Map()));

        await handler({
            event: {
                type: "message.updated",
                properties: { info: { role: "assistant", sessionID: "ses-no-finish" } },
            },
        });

        expect(getOrCreateSessionMeta(openDatabase(), "ses-no-finish").lastResponseTime).toBe(0);
    });

    it("ignores all-zero token events that would overwrite valid usage", async () => {
        useTempDataHome("context-event-zero-tokens-");
        const contextUsageMap = new Map<string, { usage: ContextUsage; updatedAt: number }>([
            [
                "ses-zero",
                { usage: { percentage: 62, inputTokens: 124_000 }, updatedAt: Date.now() },
            ],
        ]);
        const handler = createEventHandler(createDeps(contextUsageMap));

        await handler({
            event: {
                type: "message.updated",
                properties: {
                    info: {
                        role: "assistant",
                        sessionID: "ses-zero",
                        tokens: { input: 0, cache: { read: 0, write: 0 } },
                    },
                },
            },
        });

        const entry = contextUsageMap.get("ses-zero");
        expect(entry?.usage.percentage).toBe(62);
        expect(entry?.usage.inputTokens).toBe(124_000);
    });

    it("resolves model-specific cache ttl via per-model config", async () => {
        useTempDataHome("context-event-provider-model-");
        const contextUsageMap = new Map<string, { usage: ContextUsage; updatedAt: number }>();
        const deps = createDeps(contextUsageMap);
        deps.config.cache_ttl = { default: "5m", "gpt-4o": "1m" };
        const handler = createEventHandler(deps);

        await handler({
            event: {
                type: "message.updated",
                properties: {
                    info: {
                        role: "assistant",
                        finish: "stop",
                        sessionID: "ses-model",
                        providerID: "openai",
                        modelID: "gpt-4o",
                        tokens: { input: 100_000, cache: { read: 100_000, write: 0 } },
                    },
                },
            },
        });

        // Context-limit resolution is covered by event-resolvers.test.ts; here we
        // validate that per-model cache_ttl is applied via the shared event path.
        expect(getOrCreateSessionMeta(openDatabase(), "ses-model").cacheTtl).toBe("1m");
    });

    it("does not arm compartmenting for subagent sessions", async () => {
        useTempDataHome("context-event-subagent-no-compartment-");
        const contextUsageMap = new Map<string, { usage: ContextUsage; updatedAt: number }>();
        const deps = createDeps(contextUsageMap);
        updateSessionMeta(deps.db, "ses-bg", {
            isSubagent: true,
            lastContextPercentage: 64,
            timesExecuteThresholdReached: 2,
        });
        const handler = createEventHandler(deps);

        await handler({
            event: {
                type: "message.updated",
                properties: {
                    info: {
                        role: "assistant",
                        sessionID: "ses-bg",
                        tokens: { input: 120_000, cache: { read: 12_000, write: 0 } },
                    },
                },
            },
        });

        const meta = getOrCreateSessionMeta(openDatabase(), "ses-bg");
        expect(meta.compartmentInProgress).toBe(false);
        expect(meta.timesExecuteThresholdReached).toBe(2);
        expect(meta.lastContextPercentage).toBeGreaterThan(65);
    });

    it("clears historian failure state once usage drops below 90%", async () => {
        useTempDataHome("context-event-clear-historian-failure-");
        const contextUsageMap = new Map<string, { usage: ContextUsage; updatedAt: number }>();
        const deps = createDeps(contextUsageMap);
        incrementHistorianFailure(deps.db, "ses-historian-failure", "429 rate limit");
        const handler = createEventHandler(deps);

        // Use tokens that put usage well below 90% of 128K default context limit
        await handler({
            event: {
                type: "message.updated",
                properties: {
                    info: {
                        role: "assistant",
                        finish: "stop",
                        sessionID: "ses-historian-failure",
                        tokens: {
                            input: 80_000,
                            output: 0,
                            reasoning: 0,
                            cache: { read: 0, write: 0 },
                        },
                    },
                },
            },
        });

        expect(getHistorianFailureState(openDatabase(), "ses-historian-failure")).toEqual({
            failureCount: 0,
            lastError: null,
            lastFailureAt: null,
        });
    });

    it("handles compaction and session cleanup lifecycle events", async () => {
        useTempDataHome("context-event-lifecycle-");
        const contextUsageMap = new Map<string, { usage: ContextUsage; updatedAt: number }>([
            [
                "ses-clean",
                { usage: { percentage: 70, inputTokens: 140_000 }, updatedAt: Date.now() },
            ],
        ]);
        const deps = createDeps(contextUsageMap);
        const onCompacted = deps.compactionHandler.onCompacted;
        const taggerCleanup = deps.tagger.cleanup;
        const onSessionDeleted = mock(() => {});
        const handler = createEventHandler({ ...deps, onSessionDeleted });

        insertTag(deps.db, "ses-clean", "m-1", "message", 100, 1);
        incrementCompressionDepth(deps.db, "ses-clean", 1, 3);
        updateSessionMeta(deps.db, "ses-clean", { lastNudgeTokens: 20_000, isSubagent: true });

        await handler({
            event: {
                type: "session.compacted",
                properties: { sessionID: "ses-clean" },
            },
        });
        await handler({
            event: {
                type: "session.deleted",
                properties: { info: { id: "ses-clean" } },
            },
        });

        expect(onCompacted).toHaveBeenCalledWith("ses-clean", expect.anything());
        expect(contextUsageMap.has("ses-clean")).toBe(false);
        expect(taggerCleanup).toHaveBeenCalledWith("ses-clean");
        expect(onSessionDeleted).toHaveBeenCalledWith("ses-clean");
        expect(getTagsBySession(openDatabase(), "ses-clean")).toHaveLength(0);
        expect(getMaxCompressionDepth(openDatabase(), "ses-clean")).toBe(0);
        expect(getOrCreateSessionMeta(openDatabase(), "ses-clean").isSubagent).toBe(false);
    });

    it("session.deleted still removes summaries, raw history and every seeded session row", async () => {
        useTempDataHome("context-event-explicit-delete-");
        const deps = createDeps(new Map());
        const sessionId = "ses-explicit-delete";
        seedRetainedSession(deps.db, sessionId, Date.now() - 25 * 60 * 60 * 1000);
        const before = snapshotSessionRows(deps.db, sessionId);
        expect(before.compartments).toHaveLength(40);
        expect(before.source_contents).toHaveLength(1);
        expect(before.message_history_fts).toHaveLength(1);

        await createEventHandler(deps)({
            event: { type: "session.deleted", properties: { info: { id: sessionId } } },
        });

        for (const [table, rows] of Object.entries(snapshotSessionRows(deps.db, sessionId))) {
            expect(rows, `${table} retained deleted session data`).toEqual([]);
        }
    });

    it("session.deleted clears both measurement caches only for the deleted session", async () => {
        useTempDataHome("context-event-delete-measurement-caches-");
        const deps = createDeps(new Map());
        const id = "ses-delete-measurement-caches";
        const other = `${id}-other`;
        try {
            seedSessionCaches(id);
            seedSessionCaches(other);
            const before = sessionCacheBytes(id);
            expect(before.tail).toBeGreaterThan(0);
            expect(before.digests).toBeGreaterThan(0);
            expect(sessionCacheBytes(other).tail).toBeGreaterThan(0);
            expect(sessionCacheBytes(other).digests).toBeGreaterThan(0);
            const otherBefore = sessionCacheBytes(other);
            await createEventHandler(deps)({
                event: { type: "session.deleted", properties: { info: { id } } },
            });
            expect(sessionCacheBytes(id)).toEqual({ tail: 0, digests: 0 });
            expect(sessionCacheBytes(other)).toEqual(otherBefore);
        } finally {
            clearSeededSessionCaches(id);
            clearSeededSessionCaches(other);
        }
    });

    it("retries a failed deleted-session cleanup from its durable marker", async () => {
        useTempDataHome("context-event-delete-retry-");
        const deps = createDeps(new Map());
        const handler = createEventHandler(deps);
        insertTag(deps.db, "ses-delete-retry", "m-1", "message", 100, 1);
        const privateRow = deps.db
            .prepare(
                "INSERT INTO message_history_fts (session_id, message_ordinal, message_id, role, content) VALUES (?, 1, 'm-1', 'user', 'private bytes')",
            )
            .run("ses-delete-retry") as { lastInsertRowid: number | bigint };
        recordMessageFtsRowid(deps.db, "ses-delete-retry", 1, privateRow.lastInsertRowid);
        deps.db
            .prepare(
                "INSERT INTO message_history_index (session_id, last_indexed_ordinal, updated_at) VALUES (?, 1, ?)",
            )
            .run("ses-delete-retry", Date.now());

        const originalPrepare = deps.db.prepare.bind(deps.db);
        let failCleanup = true;
        (deps.db as unknown as { prepare: typeof deps.db.prepare }).prepare = ((sql: string) => {
            if (failCleanup && sql === "DELETE FROM source_contents WHERE session_id IN (?)") {
                failCleanup = false;
                throw new Error("synthetic session cleanup failure");
            }
            return originalPrepare(sql);
        }) as typeof deps.db.prepare;

        await handler({
            event: {
                type: "session.deleted",
                properties: { info: { id: "ses-delete-retry" } },
            },
        });

        expect(
            deps.db
                .prepare(
                    "SELECT COUNT(*) AS count FROM pending_session_cleanup WHERE session_id = ?",
                )
                .get("ses-delete-retry"),
        ).toEqual({ count: 1 });
        expect(countIndexedMessages("ses-delete-retry", "m-1")).toBe(1);

        (deps.db as unknown as { prepare: typeof deps.db.prepare }).prepare = originalPrepare;
        expect(retryPendingSessionCleanups(deps.db)).toEqual({
            attempted: 1,
            cleared: 1,
            failedSessionIds: [],
        });
        expect(countIndexedMessages("ses-delete-retry", "m-1")).toBe(0);
        expect(getTagsBySession(deps.db, "ses-delete-retry")).toHaveLength(0);
        expect(
            deps.db
                .prepare(
                    "SELECT COUNT(*) AS count FROM pending_session_cleanup WHERE session_id = ?",
                )
                .get("ses-delete-retry"),
        ).toEqual({ count: 0 });
    });

    it("keeps a failed Rust deletion durable until a project-scoped retry succeeds", async () => {
        useTempDataHome("context-event-rust-delete-retry-");
        const deps = createDeps(new Map());
        const sessionId = "ses-rust-delete-retry";
        const projectPath = "git:rust-delete-retry";
        insertTag(deps.db, sessionId, "m-1", "message", 100, 1);
        recordSessionProjectIdentity(deps.db, sessionId, projectPath);
        const onSessionDeleted = mock(async () => {
            throw new Error("module unavailable");
        });
        const handler = createEventHandler({
            ...deps,
            onSessionDeleted,
            rustSessionCleanup: true,
        });

        await handler({
            event: {
                type: "session.deleted",
                properties: { info: { id: sessionId } },
            },
        });

        expect(onSessionDeleted).toHaveBeenCalledWith(sessionId);
        expect(getTagsBySession(deps.db, sessionId)).toHaveLength(1);
        expect(
            deps.db
                .prepare("SELECT harness FROM pending_session_cleanup WHERE session_id = ?")
                .get(sessionId),
        ).toEqual({ harness: "opencode:rust" });
        expect(retryPendingSessionCleanups(deps.db)).toEqual({
            attempted: 0,
            cleared: 0,
            failedSessionIds: [],
        });

        // A replay after cleanup switches to TypeScript must preserve the pending
        // Rust marker and host rows until module-owned state is deleted.
        const flippedHandler = createEventHandler({
            ...deps,
            onSessionDeleted: mock(() => {}),
            rustSessionCleanup: false,
        });
        await flippedHandler({
            event: {
                type: "session.deleted",
                properties: { info: { id: sessionId } },
            },
        });
        expect(
            deps.db
                .prepare("SELECT harness FROM pending_session_cleanup WHERE session_id = ?")
                .get(sessionId),
        ).toEqual({ harness: "opencode:rust" });
        expect(getTagsBySession(deps.db, sessionId)).toHaveLength(1);

        const deleteSession = mock(async () => {});
        await expect(
            retryPendingRustSessionCleanupsForProject(deps.db, projectPath, deleteSession),
        ).resolves.toEqual({ attempted: 1, cleared: 1, failedSessionIds: [] });
        expect(deleteSession).toHaveBeenCalledWith(sessionId);
        expect(getTagsBySession(deps.db, sessionId)).toHaveLength(0);
        expect(
            deps.db
                .prepare(
                    "SELECT COUNT(*) AS count FROM pending_session_cleanup WHERE session_id = ?",
                )
                .get(sessionId),
        ).toEqual({ count: 0 });
    });

    it("preserves a failed Rust cleanup across TS → Rust → TS double flips", async () => {
        useTempDataHome("context-event-rust-delete-double-flip-ts-");
        const deps = createDeps(new Map());
        const sessionId = "ses-rust-double-flip-ts";
        const projectPath = "git:rust-double-flip-ts";
        insertTag(deps.db, sessionId, "m-1", "message", 100, 1);
        recordSessionProjectIdentity(deps.db, sessionId, projectPath);
        markSessionCleanupPending(deps.db, sessionId, true);
        const event = {
            event: { type: "session.deleted", properties: { info: { id: sessionId } } },
        } as const;

        await createEventHandler({
            ...deps,
            onSessionDeleted: mock(() => {}),
            rustSessionCleanup: false,
        })(event);
        await createEventHandler({
            ...deps,
            onSessionDeleted: mock(async () => {
                throw new Error("module unavailable");
            }),
            rustSessionCleanup: true,
        })(event);
        await createEventHandler({
            ...deps,
            onSessionDeleted: mock(() => {}),
            rustSessionCleanup: false,
        })(event);

        expect(
            deps.db
                .prepare("SELECT harness FROM pending_session_cleanup WHERE session_id = ?")
                .get(sessionId),
        ).toEqual({ harness: "opencode:rust" });
        expect(getTagsBySession(deps.db, sessionId)).toHaveLength(1);
        await retryPendingRustSessionCleanupsForProject(deps.db, projectPath, async () => {});
        expect(getTagsBySession(deps.db, sessionId)).toHaveLength(0);
    });

    it("preserves a failed Rust cleanup across Rust → TS → Rust double flips", async () => {
        useTempDataHome("context-event-rust-delete-double-flip-rust-");
        const deps = createDeps(new Map());
        const sessionId = "ses-rust-double-flip-rust";
        const projectPath = "git:rust-double-flip-rust";
        insertTag(deps.db, sessionId, "m-1", "message", 100, 1);
        recordSessionProjectIdentity(deps.db, sessionId, projectPath);
        const event = {
            event: { type: "session.deleted", properties: { info: { id: sessionId } } },
        } as const;
        const failRustDelete = () =>
            createEventHandler({
                ...deps,
                onSessionDeleted: mock(async () => {
                    throw new Error("module unavailable");
                }),
                rustSessionCleanup: true,
            })(event);

        await failRustDelete();
        await createEventHandler({
            ...deps,
            onSessionDeleted: mock(() => {}),
            rustSessionCleanup: false,
        })(event);
        await failRustDelete();

        expect(
            deps.db
                .prepare("SELECT harness FROM pending_session_cleanup WHERE session_id = ?")
                .get(sessionId),
        ).toEqual({ harness: "opencode:rust" });
        expect(getTagsBySession(deps.db, sessionId)).toHaveLength(1);
        await retryPendingRustSessionCleanupsForProject(deps.db, projectPath, async () => {});
        expect(getTagsBySession(deps.db, sessionId)).toHaveLength(0);
    });

    it("serializes the durable outcome of two concurrent session.deleted deliveries", async () => {
        useTempDataHome("context-event-rust-delete-concurrent-");
        const deps = createDeps(new Map());
        const sessionId = "ses-rust-delete-concurrent";
        insertTag(deps.db, sessionId, "m-1", "message", 100, 1);
        const first = deferred<void>();
        const second = deferred<void>();
        let calls = 0;
        const handler = createEventHandler({
            ...deps,
            rustSessionCleanup: true,
            onSessionDeleted: mock(() => (calls++ === 0 ? first.promise : second.promise)),
        });
        const event = {
            event: { type: "session.deleted", properties: { info: { id: sessionId } } },
        } as const;

        const firstDelivery = handler(event);
        const secondDelivery = handler(event);
        await Promise.resolve();
        expect(calls).toBe(2);
        expect(getTagsBySession(deps.db, sessionId)).toHaveLength(1);
        first.reject(new Error("first module delete failed"));
        second.resolve();
        await Promise.all([firstDelivery, secondDelivery]);

        expect(getTagsBySession(deps.db, sessionId)).toHaveLength(0);
        expect(
            deps.db
                .prepare(
                    "SELECT COUNT(*) AS count FROM pending_session_cleanup WHERE session_id = ?",
                )
                .get(sessionId),
        ).toEqual({ count: 0 });
    });

    it("serializes two same-tick session.deleted events through the plugin event bus", async () => {
        useTempDataHome("context-event-bus-rust-delete-concurrent-");
        const deps = createDeps(new Map());
        const sessionId = "ses-rust-delete-event-bus-concurrent";
        insertTag(deps.db, sessionId, "m-1", "message", 100, 1);
        const first = deferred<void>();
        const second = deferred<void>();
        let calls = 0;
        const magicEvent = createEventHandler({
            ...deps,
            rustSessionCleanup: true,
            onSessionDeleted: mock(() => (calls++ === 0 ? first.promise : second.promise)),
        });
        const eventBus = createPluginEventHandler({
            magicContext: { event: magicEvent as never },
        });
        const event = {
            event: { type: "session.deleted", properties: { info: { id: sessionId } } },
        } as const;

        const firstDelivery = eventBus(event as never);
        const secondDelivery = eventBus(event as never);
        await Promise.resolve();
        expect(calls).toBe(2);
        expect(getTagsBySession(deps.db, sessionId)).toHaveLength(1);
        first.reject(new Error("first module delete failed"));
        second.resolve();
        await Promise.all([firstDelivery, secondDelivery]);

        expect(getTagsBySession(deps.db, sessionId)).toHaveLength(0);
        expect(
            deps.db
                .prepare(
                    "SELECT COUNT(*) AS count FROM pending_session_cleanup WHERE session_id = ?",
                )
                .get(sessionId),
        ).toEqual({ count: 0 });
    });

    it("keeps host rows while a delete races the project-scoped Rust retry", async () => {
        useTempDataHome("context-event-rust-delete-timer-race-");
        const deps = createDeps(new Map());
        const sessionId = "ses-rust-delete-timer-race";
        const projectPath = "git:rust-delete-timer-race";
        insertTag(deps.db, sessionId, "m-1", "message", 100, 1);
        recordSessionProjectIdentity(deps.db, sessionId, projectPath);
        markSessionCleanupPending(deps.db, sessionId, true);
        const retryDelete = deferred<void>();
        const retry = retryPendingRustSessionCleanupsForProject(
            deps.db,
            projectPath,
            () => retryDelete.promise,
        );
        await Promise.resolve();

        await createEventHandler({
            ...deps,
            onSessionDeleted: mock(() => {}),
            rustSessionCleanup: false,
        })({
            event: { type: "session.deleted", properties: { info: { id: sessionId } } },
        });
        expect(getTagsBySession(deps.db, sessionId)).toHaveLength(1);

        retryDelete.resolve();
        await expect(retry).resolves.toEqual({ attempted: 1, cleared: 1, failedSessionIds: [] });
        expect(getTagsBySession(deps.db, sessionId)).toHaveLength(0);
    });

    it("cleans up removed-message tags and indexed content", async () => {
        useTempDataHome("context-event-message-removed-tags-");
        const deps = createDeps(new Map());
        const onRustWireInvalidated = mock(() => {});
        const handler = createEventHandler({ ...deps, onRustWireInvalidated });
        insertTag(deps.db, "ses-removed", "msg-removed:p0", "message", 32, 1);
        insertTag(deps.db, "ses-removed", "msg-removed:file1", "file", 48, 2);
        insertTag(deps.db, "ses-removed", "msg-keep:p0", "message", 64, 3);
        const removedRow = deps.db
            .prepare(
                "INSERT INTO message_history_fts (session_id, message_ordinal, message_id, role, content) VALUES (?, ?, ?, ?, ?)",
            )
            .run("ses-removed", 1, "msg-removed", "assistant", "removed") as {
            lastInsertRowid: number | bigint;
        };
        recordMessageFtsRowid(deps.db, "ses-removed", 1, removedRow.lastInsertRowid);
        const keptRow = deps.db
            .prepare(
                "INSERT INTO message_history_fts (session_id, message_ordinal, message_id, role, content) VALUES (?, ?, ?, ?, ?)",
            )
            .run("ses-removed", 2, "msg-keep", "assistant", "keep") as {
            lastInsertRowid: number | bigint;
        };
        recordMessageFtsRowid(deps.db, "ses-removed", 2, keptRow.lastInsertRowid);
        deps.db
            .prepare(
                "INSERT INTO message_history_index (session_id, last_indexed_ordinal, updated_at) VALUES (?, ?, ?)",
            )
            .run("ses-removed", 2, Date.now());

        await handler({
            event: {
                type: "message.removed",
                properties: { sessionID: "ses-removed", messageID: "msg-removed" },
            },
        });

        expect(getTagsBySession(openDatabase(), "ses-removed")).toEqual([
            {
                id: 3,
                tagNumber: 3,
                messageId: "msg-keep:p0",
                type: "message",
                status: "active",
                dropMode: "full",
                toolName: null,
                inputByteSize: 0,
                byteSize: 64,
                reasoningByteSize: 0,
                sessionId: "ses-removed",
                cavemanDepth: 0,
                toolOwnerMessageId: null,
                tokenCount: null,
            },
        ]);
        // These rows have no source identity, so the removed message has no known
        // position. Search stays closed until the undo is recorded; the rows follow.
        expect(isMessageIndexSearchable("ses-removed")).toBe(false);
        expect(isSessionReconciled("ses-removed")).toBe(false);
        while (getMessageIndexQueueHeapStats().queueLength > 0)
            await new Promise<void>((resolve) => setImmediate(resolve));
        expect(countIndexedMessages("ses-removed", "msg-removed")).toBe(0);
        expect(countIndexedMessages("ses-removed", "msg-keep")).toBe(0);
        expect(countMessageIndexRows("ses-removed")).toBe(0);
        expect(deps.tagger.cleanup).toHaveBeenCalledWith("ses-removed");
        expect(onRustWireInvalidated).toHaveBeenCalledWith("ses-removed");
    });

    it("hides a removed message and later ones at once, even when the cleanup fails", async () => {
        useTempDataHome("context-event-message-removed-hidden-");
        const deps = createDeps(new Map());
        const sessionId = "ses-hidden";
        const texts = ["kept words", "removed words", "later words"];
        indexMessagesAfterOrdinal(
            deps.db,
            sessionId,
            texts.map((text, index) => ({
                id: `msg-${index + 1}`,
                ordinal: index + 1,
                role: "user",
                parts: [{ type: "text", text }],
            })),
            0,
        );
        const found = (query: string) =>
            searchMessageHistory(deps.db, {
                sessionId,
                query,
                probes: [],
                limit: 5,
                collectDiagnostics: false,
                dateRange: null,
            }).results.map((hit) => hit.messageId);
        // The first transaction records the undo, the second cleans up the tags.
        const transaction = deps.db.transaction.bind(deps.db);
        let writes = 0;
        const busy = spyOn(deps.db, "transaction").mockImplementation(((fn: () => unknown) => {
            if (writes++ === 1) throw new Error("database is locked");
            return transaction(fn);
        }) as typeof deps.db.transaction);
        try {
            await createEventHandler(deps)({
                event: {
                    type: "message.removed",
                    properties: { sessionID: sessionId, messageID: "msg-2" },
                },
            });
        } finally {
            busy.mockRestore();
        }
        expect(writes).toBe(2);
        expect(deps.tagger.cleanup).not.toHaveBeenCalled();
        expect(found("removed")).toEqual([]);
        expect(found("later")).toEqual([]);
        expect(found("kept")).toEqual(["msg-1"]);
        while (getMessageIndexQueueHeapStats().queueLength > 0)
            await new Promise<void>((resolve) => setImmediate(resolve));
    });

    it("resets the reasoning watermark when removed tags exceed the remaining max tag", async () => {
        useTempDataHome("context-event-message-removed-watermark-");
        const deps = createDeps(new Map());
        const handler = createEventHandler(deps);

        insertTag(deps.db, "ses-watermark", "msg-keep:p0", "message", 32, 1);
        insertTag(deps.db, "ses-watermark", "msg-removed:p0", "message", 32, 5);
        updateSessionMeta(deps.db, "ses-watermark", { clearedReasoningThroughTag: 7 });

        await handler({
            event: {
                type: "message.removed",
                properties: { sessionID: "ses-watermark", messageID: "msg-removed" },
            },
        });

        expect(
            getOrCreateSessionMeta(openDatabase(), "ses-watermark").clearedReasoningThroughTag,
        ).toBe(1);
    });

    it("prunes only sticky-injection anchors for the removed message", async () => {
        useTempDataHome("context-event-message-removed-note-");
        const deps = createDeps(new Map());
        const handler = createEventHandler(deps);
        rememberUnpublishedAutoSearchNoHint("ses-note", "msg-note", "error");
        rememberUnpublishedAutoSearchNoHint("ses-note", "msg-other", "error");

        appendNoteNudgeAnchor(deps.db, "ses-note", "msg-note", "Remember this");
        appendNoteNudgeAnchor(deps.db, "ses-note", "msg-other", "Keep this");
        appendAutoSearchHintDecision(deps.db, "ses-note", {
            messageId: "msg-note",
            decision: "hint",
            text: "auto hint",
        });
        appendAutoSearchHintDecision(deps.db, "ses-note", {
            messageId: "msg-other",
            decision: "no-hint",
            reason: "empty",
        });

        await handler({
            event: {
                type: "message.removed",
                properties: { sessionID: "ses-note", messageID: "msg-note" },
            },
        });

        expect(getNoteNudgeAnchors(openDatabase(), "ses-note")).toEqual([
            { messageId: "msg-other", text: "Keep this" },
        ]);
        expect(getUnpublishedAutoSearchNoHint("ses-note", "msg-note")).toBeUndefined();
        expect(getUnpublishedAutoSearchNoHint("ses-note", "msg-other")).toBe("error");
        forgetUnpublishedAutoSearchNoHint("ses-note", "msg-other");
        expect(getAutoSearchHintDecisions(openDatabase(), "ses-note")).toEqual([
            { messageId: "msg-other", decision: "no-hint", reason: "empty" },
        ]);
    });

    it("clears note nudge trigger only when the removed message is the trigger", async () => {
        useTempDataHome("context-event-message-removed-note-trigger-");
        const deps = createDeps(new Map());
        const handler = createEventHandler(deps);

        deps.db
            .prepare(
                "INSERT INTO session_meta (session_id, note_nudge_trigger_pending, note_nudge_trigger_message_id) VALUES (?, ?, ?)",
            )
            .run("ses-note-trigger", 1, "msg-trigger");
        appendNoteNudgeAnchor(deps.db, "ses-note-trigger", "msg-anchor", "Keep anchor");

        await handler({
            event: {
                type: "message.removed",
                properties: { sessionID: "ses-note-trigger", messageID: "msg-trigger" },
            },
        });

        expect(getPersistedNoteNudge(openDatabase(), "ses-note-trigger")).toEqual({
            triggerPending: false,
            triggerMessageId: null,
            stickyText: null,
            stickyMessageId: null,
        });
        expect(getNoteNudgeAnchors(openDatabase(), "ses-note-trigger")).toEqual([
            { messageId: "msg-anchor", text: "Keep anchor" },
        ]);
    });

    it("removes deleted message ids from stripped placeholder state", async () => {
        useTempDataHome("context-event-message-removed-stripped-");
        const deps = createDeps(new Map());
        const handler = createEventHandler(deps);

        setStrippedPlaceholderIds(deps.db, "ses-stripped", new Set(["msg-keep"]));
        applyStrippedPlaceholderDelta(deps.db, "ses-stripped", {
            hiddenSeamAdd: ["msg-removed"],
        });

        await handler({
            event: {
                type: "message.removed",
                properties: { sessionID: "ses-stripped", messageID: "msg-removed" },
            },
        });

        expect(getStrippedPlaceholderIds(openDatabase(), "ses-stripped")).toEqual(
            new Set(["msg-keep"]),
        );
        expect(getHiddenSeamPlaceholderIds(openDatabase(), "ses-stripped")).toEqual(new Set());
    });

    it("is a no-op for removed messages with no persisted references", async () => {
        useTempDataHome("context-event-message-removed-noop-");
        const deps = createDeps(new Map());
        const handler = createEventHandler(deps);

        await handler({
            event: {
                type: "message.removed",
                properties: { sessionID: "ses-noop", messageID: "msg-missing" },
            },
        });

        expect(getTagsBySession(openDatabase(), "ses-noop")).toHaveLength(0);
        expect(countIndexedMessages("ses-noop", "msg-missing")).toBe(0);
        expect(countSessionMetaRows("ses-noop")).toBe(0);
    });
});

describe("createEventHandler — compaction-off overflow gating (issue #266 S3)", () => {
    const OVERFLOW_ERROR =
        "This model's maximum context length is 120000 tokens. Please reduce the length of the messages.";

    it.each([
        ["small", { context: 200_000, output: 32_000 }, 0],
        ["large", { context: 1_000_000, output: 32_000 }, 350_000],
        ["declared input", { context: 400_000, input: 272_000, output: 32_000 }, 0],
    ])("only learns a smaller cold cap from either OpenCode 1 event: %s", async (_name, limit, stored) => {
        useTempDataHome("cold-cap-event-");
        await refreshModelLimitsFromApi({
            config: {
                providers: async () => ({
                    data: {
                        providers: [
                            {
                                id: "gw",
                                models: { current: { limit } },
                            },
                        ],
                    },
                }),
            },
        } as Parameters<typeof refreshModelLimitsFromApi>[0]);
        const deps = createDeps(new Map());
        const error = {
            name: "ContextOverflowError",
            data: {
                message:
                    "At about 356,000 tokens, this request is too large to start a new session (limit 350,000).",
            },
        };
        const handler = createEventHandler({
            ...deps,
            getLiveModel: (id) =>
                id === "ses-error" ? { providerID: "gw", modelID: "current" } : undefined,
        });
        try {
            await handler({
                event: { type: "session.error", properties: { sessionID: "ses-error", error } },
            });
            await handler({
                event: { type: "session.error", properties: { sessionID: "unrouted", error } },
            });
            expect(getOverflowState(deps.db, "unrouted")).toMatchObject({
                needsEmergencyRecovery: true,
                detectedContextLimit: 0,
            });
            await handler({
                event: {
                    type: "message.updated",
                    properties: {
                        info: {
                            id: "msg-error",
                            sessionID: "ses-message",
                            role: "assistant",
                            providerID: "gw",
                            modelID: "current",
                            error,
                        },
                    },
                },
            });
            for (const id of ["ses-error", "ses-message"]) {
                expect(getOverflowState(deps.db, id)).toMatchObject({
                    needsEmergencyRecovery: true,
                    detectedContextLimit: stored,
                    detectedContextLimitProvenance: stored ? "prompt_only" : "unknown",
                });
            }
        } finally {
            clearModelsDevCache();
        }
    });

    function readOverflowState(sessionId: string): {
        needsEmergencyRecovery: number;
        detectedContextLimit: number;
    } {
        const row = openDatabase()
            .prepare(
                "SELECT needs_emergency_recovery, detected_context_limit FROM session_meta WHERE session_id = ?",
            )
            .get(sessionId) as
            | { needs_emergency_recovery: number | null; detected_context_limit: number | null }
            | undefined;
        return {
            needsEmergencyRecovery: row?.needs_emergency_recovery ?? 0,
            detectedContextLimit: row?.detected_context_limit ?? 0,
        };
    }

    it("compaction ON: a provider overflow arms emergency recovery (regression baseline)", async () => {
        useTempDataHome("context-event-overflow-on-");
        const deps = createDeps(new Map());
        const handler = createEventHandler(deps);

        await handler({
            event: {
                type: "session.error",
                properties: { sessionID: "ses-on", error: OVERFLOW_ERROR },
            },
        });

        const state = readOverflowState("ses-on");
        expect(state.needsEmergencyRecovery).toBe(1);
        expect(state.detectedContextLimit).toBe(120000);
    });

    it.each([
        "message.updated",
        "session.error",
    ])("shows a resend hint from %s when that is the only rejection event", async (eventType) => {
        useTempDataHome("context-event-overflow-single-carrier-");
        const handler = createEventHandler(createDeps(new Map()));
        const sessionID = `ses-notice-only-${eventType}`;
        const toasts: unknown[] = [];
        const detach = registerNotificationSink({
            sessionId: sessionID,
            protocol: 2,
            send: (notice) => toasts.push(notice.payload.message),
        });
        const assistant = (error?: string) =>
            handler({
                event: {
                    type: "message.updated",
                    properties: { info: { id: "msg-001", role: "assistant", sessionID, error } },
                },
            });
        try {
            if (eventType === "message.updated") await assistant(OVERFLOW_ERROR);
            else {
                await assistant();
                await handler({
                    event: {
                        type: "session.error",
                        properties: { sessionID, error: OVERFLOW_ERROR },
                    },
                });
            }
            expect(toasts).toEqual([
                "The provider rejected this request as too large. Send your message again; Magic Context makes room first.",
            ]);
        } finally {
            detach();
        }
    });

    it("skips the resend hint when a registered internal child has no parent metadata yet", async () => {
        useTempDataHome("context-event-overflow-hidden-carrier-");
        const sessionID = "ses-notice-hidden-no-meta";
        const deps = createDeps(new Map());
        const handler = createEventHandler({
            ...deps,
            internalChildSessions: new Set([sessionID]),
        });
        const send = mock(() => {});
        const detach = registerNotificationSink({ sessionId: sessionID, protocol: 2, send });
        try {
            await handler({
                event: {
                    type: "message.updated",
                    properties: {
                        info: {
                            id: "msg-001",
                            role: "assistant",
                            sessionID,
                            error: OVERFLOW_ERROR,
                        },
                    },
                },
            });
            expect(getOrCreateSessionMeta(deps.db, sessionID).isSubagent).toBe(false);
            expect(send).not.toHaveBeenCalled();
        } finally {
            detach();
        }
    });

    it("shows a live resend hint once per provider rejection, to its primary terminal only", async () => {
        useTempDataHome("context-event-overflow-hint-");
        const handler = createEventHandler({
            ...createDeps(new Map()),
            internalChildSessions: new Set(),
        });
        const hint =
            "The provider rejected this request as too large. Send your message again; Magic Context makes room first.";
        const primary = "ses-overflow-notice-primary";
        const child = "ses-overflow-notice-child";
        const hidden = "ses-overflow-notice-hidden";
        const live: unknown[] = [];
        const other: unknown[] = [];
        const detach = [primary, child, hidden].map((sessionId) =>
            registerNotificationSink({
                sessionId,
                protocol: 2,
                send: (notice) =>
                    (sessionId === primary ? live : other).push(notice.payload.message),
            }),
        );
        const message = (sessionID: string, id: string, error?: unknown) =>
            handler({
                event: {
                    type: "message.updated",
                    properties: { info: { role: "assistant", sessionID, id, error } },
                },
            });
        const sessionError = (sessionID: string, error: unknown) =>
            handler({
                event: { type: "session.error", properties: { sessionID, error } },
            });
        const create = (id: string, title: string) =>
            handler({
                event: {
                    type: "session.created",
                    properties: { info: { id, parentID: primary, title } },
                },
            });
        try {
            await message(primary, "msg-001");
            await sessionError(primary, OVERFLOW_ERROR);
            await message(primary, "msg-001", OVERFLOW_ERROR);
            expect(live).toEqual([hint]);

            await message(primary, "msg-002", OVERFLOW_ERROR);
            await sessionError(primary, OVERFLOW_ERROR);
            expect(live).toEqual([hint, hint]);

            await message(primary, "msg-003", { statusCode: 429, message: OVERFLOW_ERROR });
            await message(primary, "msg-004", { statusCode: 503, message: "Service unavailable" });
            await create(child, "Task child");
            await create(hidden, "magic-context-historian");
            await message(child, "msg-005", OVERFLOW_ERROR);
            await message(hidden, "msg-006", OVERFLOW_ERROR);
            expect(live).toEqual([hint, hint]);
            expect(other).toEqual([]);
            expect(
                drainNotifications(0, primary, { sessionOnly: true }).some(
                    ({ payload }) => payload.message === hint,
                ),
            ).toBe(false);
        } finally {
            for (const unregister of detach) unregister();
        }
    });

    it("uses model identity carried by session.error instead of a prior session model", async () => {
        useTempDataHome("context-event-overflow-explicit-model-");
        const deps = createDeps(new Map());
        updateSessionMeta(deps.db, "ses-explicit-model", {
            lastObservedModelKey: "prior/model",
        });
        const handler = createEventHandler(deps);

        await handler({
            event: {
                type: "session.error",
                properties: {
                    sessionID: "ses-explicit-model",
                    providerID: "current-provider",
                    modelID: "current-model",
                    error: OVERFLOW_ERROR,
                },
            },
        });

        expect(
            getOverflowState(deps.db, "ses-explicit-model", "current-provider/current-model"),
        ).toMatchObject({
            detectedContextLimit: 120_000,
            detectedContextLimitModelKey: "current-provider/current-model",
        });
    });

    it("compaction OFF: overflow never arms recovery, but the provider limit is still recorded for raw-usage math", async () => {
        useTempDataHome("context-event-overflow-off-");
        const deps = { ...createDeps(new Map()), compactionOff: true };
        const handler = createEventHandler(deps);

        await handler({
            event: {
                type: "session.error",
                properties: { sessionID: "ses-off", error: OVERFLOW_ERROR },
            },
        });

        const state = readOverflowState("ses-off");
        // The latch machinery is gated off — native compaction owns recovery.
        expect(state.needsEmergencyRecovery).toBe(0);
        // The provider-reported limit stays useful for the raw-usage % the
        // sidebar renders in this mode.
        expect(state.detectedContextLimit).toBe(120000);
    });

    it("captures session.error overflow without guessing provider metadata", async () => {
        useTempDataHome("context-event-window-report-session-error-");
        const deps = createDeps(new Map());
        updateSessionMeta(deps.db, "ses-session-error-report", {
            lastObservedModelKey: "anthropic/claude-sonnet-4-5",
        });
        const handler = createEventHandler(deps);

        await handler({
            event: {
                type: "session.error",
                properties: { sessionID: "ses-session-error-report", error: OVERFLOW_ERROR },
            },
        });

        const report = JSON.parse(readFileSync(getWindowReportsPath(), "utf8")) as Record<
            string,
            unknown
        >;
        expect(report).toMatchObject({
            access_path: "api",
            extracted_limit: 120000,
            extracted_limit_units: "provider",
            geometry: "combined",
        });
        // Session errors lack a model identity. A stale session value is not evidence.
        expect("provider_id" in report).toBe(false);
        expect("model_id" in report).toBe(false);
        // Absent = unknown routing (refuses promotion); the reporter never
        // asserts false — an explicit false would PERMIT promotion, a claim
        // the one-directional forwarder detector cannot support.
        expect("path_may_forward" in report).toBe(false);
    });

    it("captures message.updated overflow with observed model, token, and routing facts", async () => {
        useTempDataHome("context-event-window-report-message-updated-");
        const deps = createDeps(new Map());
        updateSessionMeta(deps.db, "ses-message-report", {
            lastObservedModelKey: "openrouter/anthropic/claude-sonnet-4-5",
            observedSafeInputTokens: 150,
        });
        const handler = createEventHandler(deps);

        await handler({
            event: {
                type: "message.updated",
                properties: {
                    info: {
                        id: "msg-window-report",
                        sessionID: "ses-message-report",
                        role: "assistant",
                        providerID: "openrouter",
                        modelID: "anthropic/claude-sonnet-4-5",
                        error: { message: OVERFLOW_ERROR, status: 400 },
                        finish: "stop",
                        tokens: { input: 100, cache: { read: 50, write: 0 } },
                        time: { completed: Date.now() },
                    },
                },
            },
        });

        const report = JSON.parse(readFileSync(getWindowReportsPath(), "utf8")) as Record<
            string,
            unknown
        >;
        expect(report).toMatchObject({
            provider_id: "openrouter",
            model_id: "anthropic/claude-sonnet-4-5",
            status: 400,
            attempted_tokens: 150,
            attempted_tokens_units: "estimate",
            largest_success: 150,
            largest_success_units: "estimate",
            path_may_forward: true,
            served_by_hint: "anthropic",
        });
    });

    it("does not append reports for non-overflow errors", async () => {
        useTempDataHome("context-event-window-report-non-overflow-");
        const handler = createEventHandler(createDeps(new Map()));

        await handler({
            event: {
                type: "session.error",
                properties: { sessionID: "ses-non-overflow", error: "connection timed out" },
            },
        });

        expect(existsSync(getWindowReportsPath())).toBe(false);
    });

    it("compaction OFF: message.updated overflow also records limit only, never arms", async () => {
        useTempDataHome("context-event-overflow-off-mu-");
        const deps = { ...createDeps(new Map()), compactionOff: true };
        const handler = createEventHandler(deps);

        await handler({
            event: {
                type: "message.updated",
                properties: {
                    info: {
                        id: "msg-1",
                        sessionID: "ses-off-mu",
                        role: "assistant",
                        error: OVERFLOW_ERROR,
                        finish: "stop",
                        tokens: { input: 100, cache: { read: 0, write: 0 } },
                        time: { completed: Date.now() },
                    },
                },
            },
        });

        const state = readOverflowState("ses-off-mu");
        expect(state.needsEmergencyRecovery).toBe(0);
        expect(state.detectedContextLimit).toBe(120000);
    });
});

describe("createEventHandler — context limit stays stable for one session and model", () => {
    // A 262,144-token model whose catalog output limit equals its window: the
    // output reserve is capped at a quarter of the window, leaving 196,608 usable.
    const CATALOG_USABLE = 196_608;
    const twoModels = {
        config: {
            providers: async () => ({
                data: {
                    providers: [
                        {
                            id: "test-provider",
                            models: {
                                "model-a": { limit: { context: 262_144, output: 262_144 } },
                                "model-b": { limit: { context: 262_144, output: 262_144 } },
                            },
                        },
                    ],
                },
            }),
        },
    };

    async function accepted(
        handler: ReturnType<typeof createEventHandler>,
        sessionID: string,
        modelID: string,
        input: number,
    ): Promise<void> {
        await handler({
            event: {
                type: "message.updated",
                properties: {
                    info: {
                        role: "assistant",
                        finish: "stop",
                        sessionID,
                        providerID: "test-provider",
                        modelID,
                        tokens: { input, cache: { read: 0, write: 0 } },
                    },
                },
            },
        });
    }

    function limitFor(db: ReturnType<typeof openDatabase>, sessionID: string, modelID: string) {
        return resolveLimitForTest("test-provider", modelID, { db, sessionID });
    }

    it("does not let another model's accepted request raise this model's limit", async () => {
        useTempDataHome("context-event-limit-drift-");
        await refreshModelLimitsFromApi(twoModels);
        const deps = { ...createDeps(new Map()), client: twoModels };
        const handler = createEventHandler(deps);
        const sessionID = "ses-limit-drift";

        // Model A proves a prompt above its catalog budget: a learned increase.
        await accepted(handler, sessionID, "model-a", 250_000);
        expect(getOrCreateSessionMeta(deps.db, sessionID).lastUsageContextLimit).toBe(250_000);

        // The session switches to model B. Before B's first reading, a pass
        // resolves B at its catalog budget.
        const beforeFirstReading = limitFor(deps.db, sessionID, "model-b");
        expect(beforeFirstReading).toBe(CATALOG_USABLE);

        // B's own request is accepted at 100K, below its catalog budget. Nothing
        // about B changed, so the next pass must resolve B the same way.
        await accepted(handler, sessionID, "model-b", 100_000);
        expect(getOrCreateSessionMeta(deps.db, sessionID).lastUsageContextLimit).toBe(
            CATALOG_USABLE,
        );
        expect(limitFor(deps.db, sessionID, "model-b")).toBe(beforeFirstReading);
        await accepted(handler, sessionID, "model-b", 100_000);
        expect(getOrCreateSessionMeta(deps.db, sessionID).lastUsageContextLimit).toBe(
            CATALOG_USABLE,
        );
    });

    it("keeps one model's learned limit across its consecutive readings", async () => {
        useTempDataHome("context-event-limit-steady-");
        await refreshModelLimitsFromApi(twoModels);
        const deps = { ...createDeps(new Map()), client: twoModels };
        const handler = createEventHandler(deps);
        const sessionID = "ses-limit-steady";

        await accepted(handler, sessionID, "model-a", 250_000);
        const learned = limitFor(deps.db, sessionID, "model-a");
        expect(learned).toBe(250_000);
        for (const input of [150_000, 120_000, 180_000]) {
            await accepted(handler, sessionID, "model-a", input);
            expect(getOrCreateSessionMeta(deps.db, sessionID).lastUsageContextLimit).toBe(learned);
            expect(limitFor(deps.db, sessionID, "model-a")).toBe(learned);
        }
    });
});

describe("describeContextLimitChange", () => {
    const base = {
        modelKey: "test-provider/model-a",
        limit: 196_608,
        catalog: 196_608,
        detected: 0,
        provenFloor: 150_000,
    };

    it("is silent when neither the limit nor the model changed", () => {
        expect(describeContextLimitChange(base, { ...base, provenFloor: 160_000 })).toBeNull();
    });

    it("names the input that moved the limit", () => {
        expect(
            describeContextLimitChange(base, { ...base, limit: 250_000, provenFloor: 250_000 }),
        ).toBe("context limit 196608 → 250000 (proven accepted input 150000 → 250000)");
        expect(
            describeContextLimitChange(base, { ...base, limit: 262_144, detected: 262_144 }),
        ).toBe("context limit 196608 → 262144 (overflow-detected limit 0 → 262144)");
    });

    it("reports a limit change that no input explains", () => {
        expect(describeContextLimitChange(base, { ...base, limit: 200_000 })).toBe(
            "context limit 196608 → 200000 (no input changed)",
        );
    });
});

describe("createEventHandler — a turn's final step usage", () => {
    it("keeps the final step's usage when the previous step's event finishes after it", async () => {
        useTempDataHome("context-event-final-step-order-");
        resetAuthRewarmLatchForTest();
        // The first usage event of a process re-warms the model-limit cache over
        // the SDK before it records anything. Hold that round trip open so the
        // turn's next step completes while the previous step's event still waits,
        // which is how two steps of one tool turn can finish out of order.
        const providersGate = deferred();
        const contextUsageMap = new Map<string, ContextUsageCacheEntry>();
        const deps = {
            ...createDeps(contextUsageMap),
            client: {
                config: {
                    providers: async () => {
                        await providersGate.promise;
                        return { data: { providers: [] } };
                    },
                },
            },
        };
        const handler = createEventHandler(deps);
        const stepFinish = (id: string, finish: string, input: number, read: number) =>
            handler({
                event: {
                    type: "message.updated",
                    properties: {
                        info: {
                            id,
                            role: "assistant",
                            finish,
                            sessionID: "ses-final-step",
                            providerID: "test-provider",
                            modelID: "test-model",
                            tokens: { input, cache: { read, write: 0 } },
                        },
                    },
                },
            });

        // A real report's numbers: the tool step's prompt was 2,398 + 165,393 and
        // the final step's, after a large tool output, 89,167 + 169,811.
        const toolStep = stepFinish("msg_0db8b3b020011tBWUisW3XqpeZ", "tool-calls", 2_398, 165_393);
        await waitForTimers();
        await stepFinish("msg_0db8b8a8e001DuI1o7N2LSIrjL", "stop", 89_167, 169_811);
        providersGate.resolve();
        await toolStep;

        expect(contextUsageMap.get("ses-final-step")?.usage.inputTokens).toBe(258_978);
        expect(getOrCreateSessionMeta(deps.db, "ses-final-step").lastInputTokens).toBe(258_978);
    });

    it("still records a later step whose event arrives after an earlier one", async () => {
        useTempDataHome("context-event-final-step-inorder-");
        resetAuthRewarmLatchForTest();
        const contextUsageMap = new Map<string, ContextUsageCacheEntry>();
        const deps = createDeps(contextUsageMap);
        const handler = createEventHandler(deps);
        const stepFinish = (id: string, input: number, read: number) =>
            handler({
                event: {
                    type: "message.updated",
                    properties: {
                        info: {
                            id,
                            role: "assistant",
                            finish: "stop",
                            sessionID: "ses-final-step-inorder",
                            tokens: { input, cache: { read, write: 0 } },
                        },
                    },
                },
            });

        await stepFinish("msg_0db8b3b020011tBWUisW3XqpeZ", 2_398, 165_393);
        await stepFinish("msg_0db8b8a8e001DuI1o7N2LSIrjL", 89_167, 169_811);
        // The same message publishes again when OpenCode stamps its completion
        // time; an equal id is the same reading, not a stale one.
        await stepFinish("msg_0db8b8a8e001DuI1o7N2LSIrjL", 89_167, 169_811);
        expect(contextUsageMap.get("ses-final-step-inorder")?.usage.inputTokens).toBe(258_978);
    });
});

describe("createEventHandler — usage is recorded before the model-limit refresh", () => {
    const SESSION = "ses-record-before-refresh";

    function usageEvent(id: string, input: number) {
        return {
            event: {
                type: "message.updated",
                properties: {
                    info: {
                        id,
                        role: "assistant",
                        finish: "tool-calls",
                        sessionID: SESSION,
                        providerID: "test-provider",
                        modelID: "test-model",
                        tokens: { input, cache: { read: 0, write: 0 } },
                    },
                },
            },
        };
    }

    // A providers client whose config.providers() call does not return until the
    // gate opens, then reports `limit` for test-provider/test-model.
    function stalledProvidersClient(gate: Promise<void>, limit: number) {
        const calls = { count: 0 };
        return {
            calls,
            client: {
                config: {
                    providers: async () => {
                        calls.count += 1;
                        await gate;
                        return providersClient(limit).config.providers();
                    },
                },
            },
        };
    }

    it("makes an over-limit reading visible to the next transform while the refresh is stalled", async () => {
        useTempDataHome("context-event-record-before-refresh-");
        resetAuthRewarmLatchForTest();
        await refreshModelLimitsFromApi(providersClient(30_000));
        const contextUsageMap = new Map<string, ContextUsageCacheEntry>();
        const deps: ReturnType<typeof createDeps> & { client: unknown } = {
            ...createDeps(contextUsageMap),
            client: providersClient(30_000),
        };
        const handler = createEventHandler(deps);
        const scheduler = createScheduler({ executeThresholdPercentage: 65 });

        // An in-limit reading first, handled to completion. It also spends the
        // once-per-process auth re-warm, so the stall below is the over-limit
        // refresh and nothing else.
        await handler(usageEvent("msg_0001", 2_000));
        const before = loadContextUsage(contextUsageMap, deps.db, SESSION);
        expect(before.inputTokens).toBe(2_000);
        expect(before.percentage).toBeLessThan(65);

        const gate = deferred();
        const stalled = stalledProvidersClient(gate.promise, 30_000);
        deps.client = stalled.client;
        // A reading three times the catalog limit. The handler is not awaited:
        // OpenCode runs the next transform without waiting for it.
        const pending = handler(usageEvent("msg_0002", 90_000));

        // What the next transform reads for its pressure and scheduling, read
        // before the handler has yielded even once.
        const usage = loadContextUsage(contextUsageMap, deps.db, SESSION);
        expect(usage.inputTokens).toBe(90_000);
        expect(usage.percentage).toBeGreaterThanOrEqual(95);
        const meta = getOrCreateSessionMeta(deps.db, SESSION);
        expect(meta.lastInputTokens).toBe(90_000);
        expect(scheduler.shouldExecute(meta, usage, meta.lastResponseTime, SESSION)).toBe(
            "execute",
        );

        // The over-limit refresh did start and is still waiting on the gate.
        await waitForTimers();
        expect(stalled.calls.count).toBe(1);
        expect(loadContextUsage(contextUsageMap, deps.db, SESSION).inputTokens).toBe(90_000);

        gate.resolve();
        await pending;
        expect(loadContextUsage(contextUsageMap, deps.db, SESSION).inputTokens).toBe(90_000);
    });

    it("applies a limit the refresh changed by recording the reading again", async () => {
        useTempDataHome("context-event-record-before-refresh-rerecord-");
        resetAuthRewarmLatchForTest();
        await refreshModelLimitsFromApi(providersClient(30_000));
        const contextUsageMap = new Map<string, ContextUsageCacheEntry>();
        const gate = deferred();
        const stalled = stalledProvidersClient(gate.promise, 100_000);
        const deps = { ...createDeps(contextUsageMap), client: stalled.client };
        const handler = createEventHandler(deps);

        const pending = handler(usageEvent("msg_0001", 90_000));
        // Recorded against the stale 30k catalog: the accepted 90k is the limit.
        expect(contextUsageMap.get(SESSION)?.usage.percentage).toBe(100);

        gate.resolve();
        await pending;
        const expected =
            (90_000 /
                resolveLimitForTest("test-provider", "test-model", {
                    db: deps.db,
                    sessionID: SESSION,
                })) *
            100;
        expect(expected).toBeLessThan(100);
        expect(contextUsageMap.get(SESSION)?.usage.percentage).toBeCloseTo(expected, 10);
        expect(getOrCreateSessionMeta(deps.db, SESSION).lastContextPercentage).toBeCloseTo(
            expected,
            10,
        );
    });

    it("does not let a refresh re-record a reading that a newer step replaced", async () => {
        useTempDataHome("context-event-record-before-refresh-newer-");
        resetAuthRewarmLatchForTest();
        await refreshModelLimitsFromApi(providersClient(30_000));
        const contextUsageMap = new Map<string, ContextUsageCacheEntry>();
        // Each step's refresh reports a larger catalog, so each handler would
        // record its reading again when its refresh returns. The final step's
        // refresh returns first, leaving the older step's refresh last.
        const toolGate = deferred();
        const finalGate = deferred();
        const deps: ReturnType<typeof createDeps> & { client: unknown } = {
            ...createDeps(contextUsageMap),
            client: stalledProvidersClient(toolGate.promise, 100_000).client,
        };
        const handler = createEventHandler(deps);

        const toolStep = handler(usageEvent("msg_0001", 90_000));
        deps.client = stalledProvidersClient(finalGate.promise, 100_000).client;
        const finalStep = handler(usageEvent("msg_0002", 95_000));
        expect(contextUsageMap.get(SESSION)?.usage.inputTokens).toBe(95_000);

        finalGate.resolve();
        await finalStep;
        expect(contextUsageMap.get(SESSION)?.usage.inputTokens).toBe(95_000);
        toolGate.resolve();
        await toolStep;
        expect(contextUsageMap.get(SESSION)?.usage.inputTokens).toBe(95_000);
        expect(getOrCreateSessionMeta(deps.db, SESSION).lastInputTokens).toBe(95_000);
    });

    it("keeps the newer reading when an older step's event is delivered after it", async () => {
        useTempDataHome("context-event-record-before-refresh-out-of-order-");
        resetAuthRewarmLatchForTest();
        const contextUsageMap = new Map<string, ContextUsageCacheEntry>();
        const deps = createDeps(contextUsageMap);
        const handler = createEventHandler(deps);

        await handler(usageEvent("msg_0002", 95_000));
        await handler(usageEvent("msg_0001", 90_000));
        expect(contextUsageMap.get(SESSION)?.usage.inputTokens).toBe(95_000);
        expect(getOrCreateSessionMeta(deps.db, SESSION).lastInputTokens).toBe(95_000);
    });
});

it("forwards an early dreamer model error into its active asynchronous wait", async () => {
    useTempDataHome("context-dreamer-provider-error-");
    const handler = createEventHandler(createDeps(new Map()));
    const message =
        "The supported API model names are deepseek-flash, deepseek-v4-pro, but you passed deepseek-v4-flash";
    const client = {
        session: {
            messages: async () => ({ data: [] }),
            status: async () => ({ data: {} }),
            promptAsync: async () => {
                await handler({
                    event: {
                        type: "session.error",
                        properties: {
                            sessionID: "ses-dreamer-error",
                            error: { name: "APIError", data: { statusCode: 400, message } },
                        },
                    },
                });
                return {};
            },
        },
    } as never;
    await expect(
        promptAsyncAndWaitForIdle(
            client,
            {
                path: { id: "ses-dreamer-error" },
                body: { parts: [{ type: "text", text: "map" }] },
            },
            { pollIntervalMs: 1, startGraceMs: 20 },
        ),
    ).rejects.toThrow(`${message} (status=400)`);
});
