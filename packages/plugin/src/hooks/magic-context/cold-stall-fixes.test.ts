import { expect, spyOn, test } from "bun:test";
import { createHash } from "node:crypto";
import { join } from "node:path";
import {
    clearIndexedMessages,
    getIndexableContent,
    getLastIndexedOrdinal,
    messageIndexSkipKey,
} from "../../features/magic-context/message-index";
import {
    getIndexWorkerMeasurements,
    indexSingleMessageOffThread,
} from "../../features/magic-context/message-index-async";
import { runMigrations } from "../../features/magic-context/migrations";
import { initializeDatabase } from "../../features/magic-context/storage-db";
import * as tagStorage from "../../features/magic-context/storage-tags";
import { getTagsBySession, updateTagStatus } from "../../features/magic-context/storage-tags";
import { createTagger } from "../../features/magic-context/tagger";
import {
    Database,
    indexCoordinationInput,
    withIndexChunk,
    withSqliteTransformPass,
} from "../../shared/sqlite";
import { contentTagOwnerMessageId } from "../../shared/tag-owner-id";
import { createTestTempDir } from "../../shared/test-temp-dir";
import { resetRawSessionOrdinalWarmupsForTest } from "./raw-ordinal-warmup";
import { closeReadOnlySessionDb } from "./read-session-db";
import type { MessageLike } from "./tag-messages";
import * as warmup from "./tag-owner-warmup";
import { createTransform } from "./transform";

async function fixture(run: (db: Database, path: string) => Promise<void>) {
    const { dir, cleanup } = createTestTempDir("mc-cold-stall-fixes-");
    const previous = process.env.OPENCODE_DB;
    process.env.OPENCODE_DB = join(dir, "absent-opencode.db");
    const path = join(dir, "context.db");
    const db = new Database(path);
    try {
        initializeDatabase(db);
        runMigrations(db);
        await run(db, path);
    } finally {
        resetRawSessionOrdinalWarmupsForTest();
        closeReadOnlySessionDb();
        db.close();
        if (previous === undefined) delete process.env.OPENCODE_DB;
        else process.env.OPENCODE_DB = previous;
        cleanup();
    }
}

test("a peer drop committed during the owner wait never returns on the served wire", async () => {
    await fixture(async (db, path) => {
        const session = "peer-drop";
        const peer = new Database(path);
        const source = (): MessageLike[] =>
            [
                {
                    info: { id: "old-user", role: "user", sessionID: session },
                    parts: [{ type: "text", text: "Old question" }],
                },
                {
                    info: {
                        id: "old",
                        role: "assistant",
                        sessionID: session,
                        providerID: "openai",
                        modelID: "gpt-5",
                        finish: "stop",
                    },
                    parts: [{ type: "text", text: "Durably dropped answer must not return." }],
                },
                {
                    info: { id: "new", role: "user", sessionID: session },
                    parts: [{ type: "text", text: "Continue" }],
                },
            ] as unknown as MessageLike[];
        const unavailable = spyOn(
            tagStorage,
            "tryGetReasoningTokenEstimatesByMessage",
        ).mockReturnValue(undefined);
        const wait = spyOn(warmup, "waitForTagOwners").mockImplementation(async () => {
            const tag = getTagsBySession(peer, session).find(
                (row) =>
                    row.type === "message" && contentTagOwnerMessageId(row.messageId) === "old",
            );
            expect(tag).toBeDefined();
            if (!tag) throw new Error("tag was not minted before the wait");
            updateTagStatus(peer, session, tag.tagNumber, "dropped");
            return false;
        });
        try {
            const transform = createTransform({
                db,
                tagger: createTagger(),
                scheduler: { shouldExecute: () => "execute" },
                contextUsageMap: new Map(),
                protectedTokens: 1000,
                historyRefreshSessions: new Set(),
                pendingMaterializationSessions: new Set([session]),
                lastHeuristicsTurnId: new Map(),
                historianRunnable: false,
            });
            const messages = source();
            await transform({}, { messages });
            expect(wait).toHaveBeenCalledTimes(1);
            expect(JSON.stringify(messages)).not.toContain(
                "Durably dropped answer must not return.",
            );
        } finally {
            wait.mockRestore();
            unavailable.mockRestore();
            peer.close();
        }
    });
});

test("oversized indexing uses short identity chunks, records its omission, and leaves normal messages searchable", async () => {
    await fixture(async (db) => {
        const text = "source identity semaphore ".repeat(100_000);
        const message = {
            id: "large",
            ordinal: 1,
            role: "user",
            version: "v1",
            parts: [{ type: "text", text }],
        };
        await indexSingleMessageOffThread(db, "chunks", message);
        const measured = getIndexWorkerMeasurements(db, "chunks");
        if (!measured) throw new Error("worker measurements missing");
        expect(measured.skipped).toBe(true);
        const content = getIndexableContent(message.role, message.parts);
        // Expect one commit per 256 KiB of normalized UTF-8, plus two: the first marks the
        // message index dirty from this message, so an interrupted run is picked up later,
        // and the last publishes the final identity.
        const identityChunks = Math.ceil(Buffer.byteLength(content) / (256 * 1024));
        expect(measured.commitMs).toHaveLength(identityChunks + 2);
        const record = JSON.parse(
            (
                db
                    .prepare("SELECT value FROM schema_migrations_meta WHERE key=?")
                    .get(messageIndexSkipKey("chunks", "large")) as { value: string }
            ).value,
        );
        expect(record).toMatchObject({ reason: "oversized", complete: true });
        const hash = createHash("sha256").update(content).digest("hex");
        expect(record.contentHash).toBe(hash);
        expect(getLastIndexedOrdinal(db, "chunks")).toBe(1);
        expect(db.prepare("SELECT COUNT(*) AS n FROM message_history_fts").get()).toEqual({ n: 0 });
        expect(
            await indexSingleMessageOffThread(
                db,
                "chunks",
                {
                    id: "normal",
                    ordinal: 2,
                    role: "user",
                    parts: [{ type: "text", text: "searchable sentinel" }],
                },
                { previousId: "large", between: [] },
            ),
        ).toBe(true);
        expect(
            db
                .prepare(
                    "SELECT message_id FROM message_history_fts WHERE message_history_fts MATCH 'sentinel'",
                )
                .get(),
        ).toEqual({ message_id: "normal" });
        clearIndexedMessages(db, "chunks");
        expect(
            db
                .prepare("SELECT value FROM schema_migrations_meta WHERE key=?")
                .get(messageIndexSkipKey("chunks", "large")),
        ).toBeNull();
    });
});

test("a foreground pass waits for one owned chunk before spending its SQLite budget", async () => {
    const input = indexCoordinationInput();
    let releaseChunk!: () => void;
    let chunkStarted!: () => void;
    const started = new Promise<void>((resolve) => {
        chunkStarted = resolve;
    });
    const end = new Promise<void>((resolve) => {
        releaseChunk = resolve;
    });
    // Use the real admission primitive; the async value models a chunk still in COMMIT.
    const maintenance = withIndexChunk(input, () => {
        chunkStarted();
        return end;
    });
    await started;
    let foregroundRan = false;
    const foreground = withSqliteTransformPass(async () => {
        foregroundRan = true;
    });
    await Promise.resolve();
    expect(foregroundRan).toBe(false);
    releaseChunk();
    await maintenance;
    await foreground;
    expect(foregroundRan).toBe(true);
});

test("the host stall watchdog ignores a foreground wait with regular ticks but reports a delayed tick at the threshold", async () => {
    const { dir, cleanup } = createTestTempDir("mc-index-wait-profiler-");
    const { writeFileSync, readdirSync } = await import("node:fs");
    const { createNodeHostStallProfiler } = await import("../../shared/host-stall-profiler-node");
    writeFileSync(join(dir, "enable"), JSON.stringify({ threshold_ms: 500 }));
    let now = 0;
    const callbacks = new Map<number, () => void>();
    const handle = createNodeHostStallProfiler({
        profilerDir: () => dir,
        now: () => now,
        wallNow: () => 1_700_000_000_000 + now,
        setInterval(fn, ms) {
            callbacks.set(ms, fn);
            return ms;
        },
        clearInterval: (timer) => {
            callbacks.delete(Number(timer));
        },
        rss: () => 1,
        memoryUsage: () => ({ heapUsed: 1, rss: 1 }),
        log: () => {},
        pid: process.pid,
        bunVersion: Bun.version,
        createSession: async () => ({
            connect() {},
            disconnect() {},
            post(method, _params, callback) {
                callback(
                    null,
                    method === "Profiler.stop"
                        ? { profile: { startTime: 0, endTime: 1, nodes: [] } }
                        : {},
                );
            },
        }),
    });
    const entered = Promise.withResolvers<void>();
    const release = Promise.withResolvers<void>();
    const tick = async (after: number) => {
        now += after;
        callbacks.get(250)!();
        // The profiler runs its tick and its explicit checks on the same queue.
        await handle.checkNow();
    };
    const reports = () => readdirSync(dir).filter((name) => name.startsWith("stall-"));
    try {
        handle.start();
        await handle.checkNow();
        expect(callbacks.has(250)).toBe(true);
        const input = indexCoordinationInput();
        const held = withIndexChunk(input, () => {
            entered.resolve();
            return release.promise;
        });
        await entered.promise;
        let foregroundRan = false;
        const foreground = withSqliteTransformPass(async () => {
            foregroundRan = true;
        });
        for (let i = 0; i < 6; i++) await tick(250);
        expect(foregroundRan).toBe(false);
        expect(reports()).toHaveLength(0);
        release.resolve();
        await held;
        await foreground;
        expect(foregroundRan).toBe(true);

        // Each delivery is 250 ms plus missed time. No real CPU block is needed
        // to give the watchdog the same observation as a late delivery.
        await tick(749);
        expect(reports()).toHaveLength(0);
        await tick(750);
        expect(reports()).toHaveLength(1);
    } finally {
        release.resolve();
        handle.stop();
        await handle.checkNow();
        cleanup();
    }
});
