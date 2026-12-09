import { expect, spyOn, test } from "bun:test";
import { statSync } from "node:fs";
import { patchSessionMeta } from "../../features/magic-context/__tests__/session-meta-fixture";
import { createCompactionHandler } from "../../features/magic-context/compaction";
import * as embedding from "../../features/magic-context/memory/embedding";
import { getOrCreateSessionMeta } from "../../features/magic-context/storage";
import {
    getPersistedSchemaVersion,
    LATEST_SUPPORTED_VERSION,
} from "../../features/magic-context/storage-db";
import { getAutoSearchHintDecisions } from "../../features/magic-context/storage-meta-persisted";
import { createTagger } from "../../features/magic-context/tagger";
import {
    createAutoSearchReplayFixture,
    replayHint,
    replayPrompt,
} from "../../hooks/magic-context/auto-search-replay.fixture";
import { autoSearchTestSnapshot } from "../../hooks/magic-context/auto-search-snapshot.fixture";
import * as search from "../../hooks/magic-context/auto-search-worker-client";
import { createEventHandler } from "../../hooks/magic-context/event-handler";
import { createTransform } from "../../hooks/magic-context/transform";
import type { MessageLike } from "../../hooks/magic-context/transform-operations";
import * as logger from "../../shared/logger";
import type { Database } from "../../shared/sqlite";
import { oc2ContextFixture } from "./__tests__/oc2-context.fixture";

const ledger = JSON.stringify(
    Array.from({ length: 40_000 }, (_, i) => `msg_${i.toString(36).padStart(37, "0")}`),
);

function startMeasurement(db: Database, session: string, wide: boolean) {
    if (wide) {
        patchSessionMeta(db, session, { merged_reasoning_stripped_ids: ledger });
    }
    const { file } = db.prepare("PRAGMA database_list").get() as { file: string };
    const { page_size: pageSize } = db.prepare("PRAGMA page_size").get() as { page_size: number };
    const { sqlite } = db.prepare("SELECT sqlite_version() AS sqlite").get() as { sqlite: string };
    const schema = getPersistedSchemaVersion(db);
    console.log({ sqlite, schema, pageSize });
    expect(schema).toBe(LATEST_SUPPORTED_VERSION);
    db.exec("PRAGMA wal_autocheckpoint=0; PRAGMA wal_checkpoint(TRUNCATE)");
    const walBytes = () => statSync(`${file}-wal`).size;
    expect(walBytes()).toBe(0);
    return { walBytes, frameBytes: pageSize + 24 };
}

function fakeSearch() {
    const snapshot = spyOn(embedding, "getProjectEmbeddingSnapshot").mockImplementation((project) =>
        autoSearchTestSnapshot(project),
    );
    const lookup = spyOn(search, "searchAutoHint").mockResolvedValue([replayHint]);
    const log = spyOn(logger, "sessionLog");
    return {
        setHint(serveHint: boolean) {
            lookup.mockResolvedValue(serveHint ? [replayHint] : []);
        },
        calls: () =>
            JSON.stringify(log.mock.calls.filter(([, line]) => line.includes("auto-search"))),
        restore() {
            lookup.mockRestore();
            snapshot.mockRestore();
            log.mockRestore();
        },
    };
}

async function runOc1(wide: boolean, serveHint: boolean) {
    const fixture = createAutoSearchReplayFixture("opencode", "whole-prompt-wal");
    const searchFixture = fakeSearch();
    const { db, sessionId } = fixture;
    const model = { providerID: "test-provider", modelID: "test-model" };
    const tagger = createTagger();
    const contextUsageMap = new Map();
    const onEvent = createEventHandler({
        db,
        tagger,
        contextUsageMap,
        config: { cache_ttl: "5m" },
        compactionHandler: createCompactionHandler(),
        client: {},
    });
    const transform = createTransform({
        db,
        tagger,
        contextUsageMap,
        historyRefreshSessions: new Set(),
        pendingMaterializationSessions: new Set(),
        lastHeuristicsTurnId: new Map(),
        liveModelBySession: new Map([[sessionId, model]]),
        scheduler: { shouldExecute: () => "defer" },
        directory: fixture.directory,
        projectPath: fixture.projectPath,
        sessionDirectoryBySession: new Map([[sessionId, fixture.directory]]),
        memoryConfig: { enabled: true, injectionBudgetTokens: 1000, autoPromote: false },
        storeGeneration: "v1",
        historianRunnable: false,
        autoSearch: { enabled: true, scoreThreshold: 0.6, minPromptChars: 12 },
    });
    const user = (id: string): MessageLike => ({
        info: { id, sessionID: sessionId, role: "user", time: { created: Date.now() } },
        parts: [{ type: "text", text: replayPrompt }],
    });
    const completion = (id: string, input: number, completed: number) =>
        onEvent({
            event: {
                type: "message.updated",
                properties: {
                    info: {
                        id,
                        sessionID: sessionId,
                        role: "assistant",
                        finish: "stop",
                        ...model,
                        time: { created: completed - 1, completed },
                        tokens: { input, output: 900, reasoning: 0, cache: { read: 0, write: 0 } },
                    },
                },
            },
        });
    try {
        const assistant = (id: string): MessageLike => ({
            info: { id, sessionID: sessionId, role: "assistant", ...model },
            parts: [{ type: "text", text: "The component owns the retry budget." }],
        });
        const now = Date.now();
        // SQLite encodes tag counters 0 and 1 without a payload. Measure after
        // they enter their usual width, not across that startup change.
        await transform({}, { messages: [user("u1")] });
        await completion("a1", 17_123, now - 2000);
        await transform({}, { messages: [user("u1"), assistant("a1"), user("u2")] });
        await completion("a2", 18_123, now - 1000);
        expect(getOrCreateSessionMeta(db, sessionId).lastInputTokens).toBe(18_123);
        const measure = startMeasurement(db, sessionId, wide);
        searchFixture.setHint(serveHint);
        const request = {
            messages: [user("u1"), assistant("a1"), user("u2"), assistant("a2"), user("u3")],
        };
        await transform({}, request);
        if (serveHint)
            expect(JSON.stringify(request), searchFixture.calls()).toContain(replayHint.content);
        else
            expect(JSON.stringify(request.messages.at(-1)), searchFixture.calls()).not.toContain(
                replayHint.content,
            );
        const afterRequest = measure.walBytes();
        await completion("a3", 19_123, now);
        expect(getOrCreateSessionMeta(db, sessionId).lastInputTokens).toBe(19_123);
        expect(
            getAutoSearchHintDecisions(db, sessionId).find(({ messageId }) => messageId === "u3")
                ?.decision,
        ).toBe(serveHint ? "hint" : "no-hint");
        return { afterRequest, total: measure.walBytes(), frameBytes: measure.frameBytes };
    } finally {
        searchFixture.restore();
        fixture.close();
    }
}

async function runOc2(wide: boolean, serveHint: boolean) {
    const f = await oc2ContextFixture(1091, {
        area: "prompt-wal",
        temporal: false,
        instructions: false,
        configOverrides: {
            memory: {
                enabled: true,
                auto_search: { enabled: true },
                git_commit_indexing: { enabled: false },
            },
        },
    });
    const searchFixture = fakeSearch();
    try {
        f.user(replayPrompt, 0);
        await f.pass();
        f.respond(1, 18_123);
        await f.pass();
        expect(getOrCreateSessionMeta(f.db, f.session).lastInputTokens).toBe(18_123);

        const measure = startMeasurement(f.db, f.session, wide);
        searchFixture.setHint(serveHint);
        f.user(replayPrompt, 0);
        const prompt = f.rows.at(-1)!.id;
        const request = await f.pass();
        if (serveHint) expect(request.bytes, searchFixture.calls()).toContain(replayHint.content);
        const afterRequest = measure.walBytes();
        f.respond(1, 19_123);
        await f.pass();
        expect(getOrCreateSessionMeta(f.db, f.session).lastInputTokens).toBe(19_123);
        expect(
            getAutoSearchHintDecisions(f.db, f.session).find(
                ({ messageId }) => messageId === prompt,
            )?.decision,
        ).toBe(serveHint ? "hint" : "no-hint");
        return { afterRequest, total: measure.walBytes(), frameBytes: measure.frameBytes };
    } finally {
        searchFixture.restore();
        await f.cleanup();
    }
}

for (const [host, run, smallFrames] of [
    ["OpenCode 1", runOc1, 23],
    ["OpenCode 2", runOc2, 27],
] as const) {
    test(`${host} whole-turn WAL added by a hint fits the narrow and wide budgets`, async () => {
        const narrowControl = await run(false, false);
        const narrow = await run(false, true);
        const wideControl = await run(true, false);
        const wide = await run(true, true);
        // The paired turn still performs lookup, base bookkeeping and completion.
        // Only the added hint writes count against the budget, not the chunked
        // store's ordinary WAL traffic in the no-hint control.
        const narrowCost = narrow.total - narrowControl.total;
        const wideCost = wide.total - wideControl.total;
        console.log({ host, narrow, wide, narrowCost, wideCost });
        expect(narrowCost).toBeLessThanOrEqual(32 + smallFrames * narrow.frameBytes);
        expect(wide.total).toBeGreaterThan(wide.afterRequest);
        expect(wideCost - narrowCost).toBeLessThanOrEqual(4 * wide.frameBytes);
    });
}
