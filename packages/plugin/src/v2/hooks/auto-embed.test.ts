import { expect, jest, mock, spyOn, test } from "bun:test";
import { mkdirSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import * as localPooling from "../../features/magic-context/memory/local-embedding-pooling";
import { resolveProjectIdentity } from "../../features/magic-context/memory/project-identity";
import * as embeddings from "../../features/magic-context/project-embedding-registry";
import { closeDatabase, openDatabase } from "../../features/magic-context/storage";
import {
    autoEmbedAttemptedBySession,
    autoEmbedRetryAfterBySession,
    clearEmbedSessionState,
    embedPauseBySession,
    embedRunStateBySession,
} from "../../hooks/magic-context/embed-session-state";
import * as logger from "../../shared/logger";
import { cleanupTestTempDir, createTestTempDir } from "../../shared/test-temp-dir";
import { createV2EmbeddingScope } from "./embedding-lifecycle";
import { createV2AutoEmbedSession } from "./transform-features";

async function runScheduledWork() {
    jest.runOnlyPendingTimers();
    // Let registration and the mocked database work finish on the promise queue.
    await new Promise<void>((resolve) => setImmediate(resolve));
}

test("v2 automatic embedding silently drains once and respects a paused session", async () => {
    const dir = createTestTempDir("v2-auto-embed-").dir;
    const db = openDatabase(`${dir}/context.db`);
    if (!db) throw new Error("throwaway store unavailable");
    const register = mock(async () => {});
    const snapshot = spyOn(embeddings, "getProjectEmbeddingSnapshot").mockReturnValue(undefined);
    const coverage = spyOn(embeddings, "getAutoEmbeddingSessionCoverage")
        .mockResolvedValueOnce({ enabled: true, total: 2, embedded: 0 })
        .mockResolvedValue({ enabled: true, total: 2, embedded: 2 });
    const drain = spyOn(embeddings, "embedSessionCompartmentChunks").mockResolvedValue({
        status: "done",
        embedded: 2,
        total: 2,
        failed: 0,
    });
    jest.useFakeTimers({ doNotFake: ["setImmediate"] });
    try {
        const deps = { db, resolveDirectory: () => dir, recompProgressBySession: new Map() };
        const run = createV2AutoEmbedSession(deps, register);
        run("ses709embed");
        run("ses709embed");
        await runScheduledWork();
        expect(autoEmbedAttemptedBySession.has("ses709embed")).toBe(true);
        expect(embedRunStateBySession.has("ses709embed")).toBe(false);
        expect(register).toHaveBeenCalledTimes(1);
        expect(register).toHaveBeenCalledWith(dir, db, { preflightLocalPooling: true });
        expect(coverage).toHaveBeenCalledTimes(2);
        expect(drain).toHaveBeenCalledTimes(1);
        expect(drain).toHaveBeenCalledWith(db, expect.any(String), "ses709embed", {
            signal: expect.any(AbortSignal),
            automatic: true,
        });
        embedPauseBySession.add("ses709paused");
        run("ses709paused");
        await runScheduledWork();
        expect(coverage).toHaveBeenCalledTimes(2);
    } finally {
        jest.useRealTimers();
        clearEmbedSessionState("ses709embed");
        clearEmbedSessionState("ses709paused");
        snapshot.mockRestore();
        coverage.mockRestore();
        drain.mockRestore();
        closeDatabase();
        cleanupTestTempDir(dir);
    }
});

test.each([
    "local",
    "openai-compatible",
] as const)("v2 automatic backfill completes without a pooling retry for %s", async (provider) => {
    const { dir } = createTestTempDir("v2-auto-pooling-");
    const db = openDatabase(join(dir, "context.db"));
    const model = `oc2-pooling-${provider}`;
    const session = `oc2-backfill-${provider}`;
    const configHome = join(dir, "config");
    const priorConfigHome = process.env.XDG_CONFIG_HOME;
    mkdirSync(join(configHome, "cortexkit"), { recursive: true });
    writeFileSync(
        join(configHome, "cortexkit", "magic-context.jsonc"),
        JSON.stringify({
            embedding: { provider, model, endpoint: "http://127.0.0.1:9/v1" },
        }),
    );
    localPooling.__setLocalEmbeddingPoolingForTests(
        model,
        localPooling.UNRESOLVED_LOCAL_EMBEDDING_POOLING,
    );
    const preflight = spyOn(localPooling, "preflightLocalEmbeddingPooling").mockImplementation(
        async (requestedModel) => {
            const metadata: localPooling.LocalEmbeddingPoolingMetadata = {
                status: "ready",
                pooling: "cls",
                normalize: true,
                declared: true,
                reason: "fixture declares CLS pooling",
            };
            localPooling.__setLocalEmbeddingPoolingForTests(requestedModel, metadata);
            return metadata;
        },
    );
    const coverage = spyOn(embeddings, "getAutoEmbeddingSessionCoverage")
        .mockResolvedValueOnce({ enabled: true, total: 1, embedded: 0 })
        .mockResolvedValue({ enabled: true, total: 1, embedded: 1 });
    const drain = spyOn(embeddings, "embedSessionCompartmentChunks").mockResolvedValue({
        status: "done",
        embedded: 1,
        total: 1,
        failed: 0,
    });
    const logs = spyOn(logger, "log");
    const scope = createV2EmbeddingScope();
    jest.useFakeTimers({ doNotFake: ["setImmediate"] });
    jest.setSystemTime(new Date("2030-01-01T00:00:00Z"));
    try {
        process.env.XDG_CONFIG_HOME = configHome;
        // Use the real lifecycle registration callback passed by the v2 context hook.
        const run = createV2AutoEmbedSession(
            { db, resolveDirectory: () => dir, recompProgressBySession: new Map() },
            scope.ensureRegistered,
        );
        run(session);
        await runScheduledWork();
        const retryDelay = () => {
            const retryAt = autoEmbedRetryAfterBySession.get(session);
            return retryAt === undefined ? undefined : retryAt - Date.now();
        };
        const firstRetry = retryDelay();
        jest.advanceTimersByTime(60_000);
        run(session);
        await runScheduledWork();

        expect({
            outcome: logs.mock.calls
                .flatMap(([line]) => (typeof line === "string" ? [line] : []))
                .filter((line) => /session backfill (complete|stop)/.test(line)),
            completed: autoEmbedAttemptedBySession.has(session),
            firstRetry,
            nextRetry: retryDelay(),
        }).toEqual({
            outcome: [`[magic-context] session backfill complete session=${session} reason=done`],
            completed: true,
            firstRetry: undefined,
            nextRetry: undefined,
        });
        expect(coverage).toHaveBeenCalledTimes(2);
        expect(drain).toHaveBeenCalledTimes(1);
        expect(embeddings.getProjectEmbeddingSnapshot(resolveProjectIdentity(dir))).toMatchObject({
            provider,
            model,
        });
        if (provider === "local") {
            expect(preflight).toHaveBeenCalledTimes(1);
            expect(preflight).toHaveBeenCalledWith(model);
        } else {
            expect(preflight).not.toHaveBeenCalled();
        }
    } finally {
        jest.useRealTimers();
        if (priorConfigHome === undefined) delete process.env.XDG_CONFIG_HOME;
        else process.env.XDG_CONFIG_HOME = priorConfigHome;
        clearEmbedSessionState(session);
        await scope.dispose();
        preflight.mockRestore();
        coverage.mockRestore();
        drain.mockRestore();
        logs.mockRestore();
        localPooling.__resetLocalEmbeddingPoolingForTests();
        closeDatabase();
        cleanupTestTempDir(dir);
    }
});
