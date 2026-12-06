/// <reference types="bun-types" />

import { afterEach, describe, expect, it, spyOn } from "bun:test";
import { writeFileSync } from "node:fs";
import { join } from "node:path";
import * as localPooling from "../../features/magic-context/memory/local-embedding-pooling";
import * as projectIdentity from "../../features/magic-context/memory/project-identity";
import * as registry from "../../features/magic-context/project-embedding-registry";
import { closeDatabase, openDatabase } from "../../features/magic-context/storage";
import * as bootstrap from "../../plugin/embedding-bootstrap";
import type { Database } from "../../shared/sqlite";
import { cleanupTestTempDir, createTestTempDir } from "../../shared/test-temp-dir";
import type { RecompProgress } from "./compartment-runner-types";
import { runEmbedHistoryDrain } from "./embed-history-runner";
import { embedRunStateBySession } from "./embed-session-state";

const restores: Array<() => void> = [];

afterEach(() => {
    for (const restore of restores.splice(0)) restore();
    embedRunStateBySession.clear();
});

function stubProjectResolution(registration: Promise<void> = Promise.resolve()): {
    registrations: () => number;
} {
    let registrations = 0;
    const register = spyOn(bootstrap, "ensureProjectRegisteredFromOpenCodeDirectory");
    register.mockImplementation(async () => {
        registrations += 1;
        await registration;
    });
    const identity = spyOn(projectIdentity, "resolveProjectIdentityForSession");
    identity.mockImplementation(() => "project-identity");
    const coverage = spyOn(registry, "getEmbeddingCoverageStatus");
    coverage.mockImplementation(
        () =>
            ({ session: { embedded: 1, total: 4 } }) as ReturnType<
                typeof registry.getEmbeddingCoverageStatus
            >,
    );
    restores.push(
        () => register.mockRestore(),
        () => identity.mockRestore(),
        () => coverage.mockRestore(),
    );
    return { registrations: () => registrations };
}

function deps(progress: Map<string, RecompProgress>) {
    return {
        db: {} as Database,
        resolveDirectory: () => "/tmp/project",
        recompProgressBySession: progress,
    };
}

describe("runEmbedHistoryDrain", () => {
    it("starts with legacy mean pooling when the local metadata fetch fails", async () => {
        const { dir } = createTestTempDir("oc-embed-offline-");
        const model = "fixtures/oc-offline-pooling";
        const db = openDatabase(join(dir, "context.db"));
        writeFileSync(
            join(dir, "magic-context.jsonc"),
            JSON.stringify({ embedding: { provider: "local", model } }),
        );
        localPooling.__setLocalEmbeddingPoolingForTests(
            model,
            localPooling.UNRESOLVED_LOCAL_EMBEDDING_POOLING,
        );
        const fetchMetadata = spyOn(globalThis, "fetch").mockRejectedValue(new Error("offline"));
        const embed = spyOn(registry, "embedSessionCompartmentChunks").mockImplementation(
            async (_db, identity) => {
                expect(fetchMetadata).toHaveBeenCalledTimes(1);
                expect(registry.getProjectEmbeddingSnapshot(identity)).toMatchObject({
                    provider: "local",
                    historyEnabled: true,
                });
                expect(localPooling.getCachedLocalEmbeddingPooling(model)).toMatchObject({
                    status: "unresolved",
                    pooling: "mean",
                });
                return { status: "done", embedded: 1, total: 1, failed: 0 };
            },
        );
        try {
            expect(
                await runEmbedHistoryDrain(
                    { db, resolveDirectory: () => dir, recompProgressBySession: new Map() },
                    "oc-offline-pooling-session",
                ),
            ).toBe("Embedded 1 compartment of history for semantic search.");
            expect(embed).toHaveBeenCalledTimes(1);
        } finally {
            embed.mockRestore();
            fetchMetadata.mockRestore();
            registry._resetProjectEmbeddingRegistryForTests();
            localPooling.__resetLocalEmbeddingPoolingForTests();
            closeDatabase();
            cleanupTestTempDir(dir);
        }
    });

    it("leaves a failed progress entry, not a running one, when the drain throws", async () => {
        stubProjectResolution();
        const embed = spyOn(registry, "embedSessionCompartmentChunks");
        embed.mockImplementation(async () => {
            throw new Error("database is locked");
        });
        restores.push(() => embed.mockRestore());
        const progress = new Map<string, RecompProgress>();

        await expect(runEmbedHistoryDrain(deps(progress), "ses-throw")).rejects.toThrow(
            "database is locked",
        );

        expect(progress.get("ses-throw")).toMatchObject({
            kind: "embed",
            phase: "failed",
            message: "Embedding stopped: database is locked",
        });
        expect(embedRunStateBySession.has("ses-throw")).toBe(false);
    });

    it("answers a second start as already running while the first is still registering", async () => {
        let finishRegistration!: () => void;
        const registration = new Promise<void>((resolve) => {
            finishRegistration = resolve;
        });
        const { registrations } = stubProjectResolution(registration);
        const signals: AbortSignal[] = [];
        const embed = spyOn(registry, "embedSessionCompartmentChunks");
        embed.mockImplementation(async (_db, _identity, _session, options) => {
            if (options?.signal) signals.push(options.signal);
            return options?.signal?.aborted
                ? { status: "aborted" as const, embedded: 1, total: 4, failed: 0 }
                : { status: "done" as const, embedded: 3, total: 4, failed: 0 };
        });
        restores.push(() => embed.mockRestore());
        const progress = new Map<string, RecompProgress>();

        const first = runEmbedHistoryDrain(deps(progress), "ses-race");
        const second = runEmbedHistoryDrain(deps(progress), "ses-race");

        try {
            // While the first registration is held, the competing start must
            // return without requesting project registration again.
            expect(registrations()).toBe(1);
            expect(await second).toBe("Embedding is already running for this session.");
        } finally {
            finishRegistration();
            await Promise.allSettled([first, second]);
        }
        expect(await first).toBe("Embedded 3 compartments of history for semantic search.");
        expect(signals).toHaveLength(1);
        expect(signals[0]?.aborted).toBe(false);
    });
});
