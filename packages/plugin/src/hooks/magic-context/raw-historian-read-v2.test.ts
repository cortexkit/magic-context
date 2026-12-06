import { expect, it, spyOn } from "bun:test";
import { join } from "node:path";
import {
    contextStore,
    fixture,
    messageId,
    SESSION,
} from "../../features/magic-context/__tests__/host-stalls.fixture";
import { Database } from "../../shared/sqlite";
import { createV2RawMessageProvider, createV2RawMessageReader } from "../../v2/hooks/store";
import { V2StoreReader, V2StoreReaderPool } from "../../v2/store-reader";
import { runCompartmentAgent } from "./compartment-runner-incremental";
import {
    type ProtectedTailBoundarySnapshot,
    validateBoundarySnapshot,
} from "./protected-tail-boundary";
import { validateBoundarySnapshotOffThread } from "./raw-exact-ordinal-read";
import {
    createV2HistorianReader,
    decodeHistorianChunk,
    type V2HistorianReader,
} from "./raw-historian-read";
import * as warmup from "./raw-ordinal-warmup";
import {
    readRawSessionMessageRange,
    readSessionChunk,
    setBoundedRawMessageProvider,
} from "./read-session-chunk";
import { computeRawRangeFingerprint } from "./read-session-true-raw-tokens";

async function withLargeV2History(
    check: (setup: {
        db: Database;
        raw: Database;
        directory: string;
        path: string;
        historian: V2HistorianReader;
        snapshot: ProtectedTailBoundarySnapshot;
        rowsRead: () => number;
        clearRows: () => void;
    }) => Promise<void>,
    seed?: number,
) {
    const f = fixture();
    const path = join(f.dir, "host.db");
    const raw = new Database(path);
    const db = contextStore(join(f.dir, "context.db"));
    const pool = new V2StoreReaderPool();
    const historian = createV2HistorianReader((file) => {
        const reader = pool.open(file);
        try {
            return reader.readRevision();
        } finally {
            reader.close();
        }
    });
    const provider = createV2RawMessageProvider(
        createV2RawMessageReader(() => pool.open(path), path),
        SESSION,
    );
    provider.workerSource!.historian = historian;
    const unregister = setBoundedRawMessageProvider(SESSION, provider);
    const page = spyOn(V2StoreReader.prototype, "messagePage");
    try {
        raw.exec(`CREATE TABLE session_message (id TEXT PRIMARY KEY, session_id TEXT, type TEXT, seq INTEGER, time_created INTEGER, data TEXT);
            CREATE UNIQUE INDEX session_message_session_seq_idx ON session_message(session_id, seq);`);
        const insert = raw.prepare("INSERT INTO session_message VALUES (?, ?, ?, ?, ?, ?)");
        const output = "0123456789abcdef".repeat(12_288);
        if (seed !== undefined)
            raw.exec(`CREATE TABLE session_part (message_id TEXT, session_id TEXT, ordinal INTEGER,
                data TEXT, PRIMARY KEY (message_id, ordinal))`);
        const insertPart =
            seed === undefined
                ? undefined
                : raw.prepare("INSERT INTO session_part VALUES (?, ?, 0, ?)");
        let state = seed ?? 0;
        raw.transaction(() => {
            for (let i = 1; i <= 240; i++) {
                state = (Math.imul(state, 1664525) + 1013904223) >>> 0;
                let choice = seed === undefined ? 0 : (state >>> 16) % 5;
                if (i === 17) choice = 0;
                if (seed !== undefined && i === 18) choice = 2;
                if (seed !== undefined && (i % 32 === 20 || i % 32 === 21)) choice = 3;
                const callId = `call-${Math.floor(i / 2)}`;
                const tool = {
                    type: "tool",
                    id: seed === undefined ? `call-${i}` : callId,
                    name: "read",
                    state: {
                        status: "completed",
                        input: { filePath: `fixture-${i}.txt` },
                        content: [
                            {
                                type: "text",
                                text: seed === undefined || i === 17 ? output : `Read ${i}.`,
                            },
                        ],
                    },
                };
                const split =
                    i % 2 === 0
                        ? {
                              ...tool,
                              type: "tool-invocation",
                              callID: callId,
                              args: tool.state.input,
                              state: { status: "running", input: tool.state.input },
                          }
                        : { ...tool, type: "tool-result", callID: callId, output: `Result ${i}.` };
                const part =
                    choice === 3
                        ? split
                        : choice === 4
                          ? { type: "text", text: `Reviewed section ${i}.` }
                          : tool;
                const id = messageId(i);
                const row =
                    choice === 1
                        ? { text: `Review section ${i}.` }
                        : { content: choice === 2 ? [] : [part] };
                insert.run(
                    id,
                    SESSION,
                    choice === 1 ? "user" : "assistant",
                    i * 2,
                    i,
                    JSON.stringify(row),
                );
                if (choice === 2) insertPart?.run(id, SESSION, JSON.stringify(part));
                if (seed !== undefined && i % 40 === 0) {
                    insert.run(
                        `fold-${i}`,
                        SESSION,
                        "compaction",
                        i * 2 + 1,
                        i,
                        '{"status":"completed"}',
                    );
                }
            }
            insert.run("instruction", SESSION, "system", 3, 1, '{"text":"Host instruction"}');
        })();
        const snapshot: ProtectedTailBoundarySnapshot = {
            sessionId: SESSION,
            mode: "incremental-runner",
            offset: 1,
            offsetMessageId: messageId(1),
            protectedTailStart: 238,
            protectedTailStartMessageId: messageId(237),
            eligibleEndOrdinal: 238,
            eligibleEndMessageId: messageId(236),
            rawMessageCountAtTrigger: 241,
            rawLastMessageIdAtTrigger: messageId(240),
            N: 0,
            usagePercentage: 50,
            usageInputTokens: 1000,
            usageSource: "live",
            contextLimit: 128_000,
            executeThresholdPercentage: 65,
            triggerBudget: 1000,
            priorBoundaryOrdinal: 238,
            migrationFloorActive: false,
            providerShapeVersion: "opencode-v1",
            cacheNamespace: `test:${SESSION}`,
            createdAt: 0,
            rawRangeFingerprint: computeRawRangeFingerprint(
                readRawSessionMessageRange(SESSION, 1, 237),
                1,
                238,
            ),
            trueRawEligibleTokens: 1000,
            summaryRemovedEligibleTokens: 1000,
            oversizeAtomicUnit: false,
            boundaryReason: "test-legacy",
        };
        page.mockClear();
        await check({
            db,
            raw,
            directory: f.dir,
            path,
            historian,
            snapshot,
            rowsRead: () =>
                page.mock.results.reduce(
                    (total, result) => total + (result.type === "return" ? result.value.length : 0),
                    0,
                ),
            clearRows: () => page.mockClear(),
        });
    } finally {
        page.mockRestore();
        unregister();
        await historian.stop();
        pool.close();
        db.close();
        raw.close();
        f.cleanup();
    }
}

it("validates a V2 historian boundary without reading host pages on the serving thread", async () => {
    await withLargeV2History(async ({ db, snapshot, rowsRead, clearRows }) => {
        expect(validateBoundarySnapshot({ db, snapshot })).toEqual({ ok: true });
        expect(rowsRead()).toBe(237);
        clearRows();

        expect(await validateBoundarySnapshotOffThread({ db, snapshot })).toEqual({
            kind: "validated",
            result: { ok: true },
        });
        expect(rowsRead()).toBe(0);
    });
});

it("matches synchronous chunk text, ordinals and digests across generated V2 stores", async () => {
    for (const seed of [17, 391, 1089]) {
        await withLargeV2History(async ({ path, historian, rowsRead, clearRows }) => {
            for (const [tokens, start, end] of [
                [200, 1, 39],
                [2_000, 16, 108],
                [20_000, 27, 238],
            ] as const) {
                const options = { captureInputDigests: true };
                const expected = readSessionChunk(SESSION, tokens, start, end, options);
                expect(rowsRead()).toBeGreaterThan(0);
                clearRows();
                const reply = await historian.read(
                    path,
                    SESSION,
                    { kind: "chunk", args: [tokens, start, end, options] },
                    () => true,
                );
                if (reply.kind !== "chunk")
                    throw new Error(`Expected chunk, got ${JSON.stringify(reply)}`);
                const actual = decodeHistorianChunk(reply.chunk);
                expect(actual).toEqual(expected);
                expect([...(actual.inputDigests ?? [])]).toEqual([
                    ...(expected.inputDigests ?? []),
                ]);
                expect(actual.lines.map((line) => line.commitHashes)).toEqual(
                    expected.lines.map((line) => line.commitHashes),
                );
                expect(rowsRead()).toBe(0);
                expect(actual.lines.filter((line) => line.messageId === "instruction").length).toBe(
                    expected.lines.filter((line) => line.messageId === "instruction").length,
                );
            }
        }, seed);
    }
});

it("defers a worker result when the store changes before use", async () => {
    await withLargeV2History(async ({ db, raw, snapshot, rowsRead }) => {
        const run = warmup.runSessionWarmupWorker;
        const spy = spyOn(warmup, "runSessionWarmupWorker").mockImplementation(async (...args) => {
            const result = await run(...args);
            raw.prepare("UPDATE session_message SET data = ? WHERE id = ?").run(
                '{"content":[{"type":"text","text":"New content"}]}',
                messageId(17),
            );
            return result;
        });
        try {
            expect(await validateBoundarySnapshotOffThread({ db, snapshot })).toEqual({
                kind: "not-ready",
                reason: "source-changed",
            });
            expect(rowsRead()).toBe(0);
        } finally {
            spy.mockRestore();
        }
    }, 491);
});

it("bounds a worker reply before transferring it", async () => {
    await withLargeV2History(async ({ raw, path, historian, rowsRead }) => {
        const update = raw.prepare("UPDATE session_message SET id = ? WHERE id = ?");
        const text = "x".repeat(600_000);
        raw.transaction(() => {
            for (let i = 1; i <= 8; i++) update.run(`${i}-${text}`, messageId(i));
        })();
        const result = await historian.read(
            path,
            SESSION,
            { kind: "ids", ordinals: [1, 2, 3, 4, 5, 6, 7, 8, 9] },
            () => true,
        );
        expect(result).toEqual({ kind: "not-ready", reason: "worker-failed" });
        expect(rowsRead()).toBe(0);
    }, 707);
});

it("reads on the serving thread once after three no-progress worker deferrals", async () => {
    await withLargeV2History(async ({ db, directory, snapshot, rowsRead, clearRows }) => {
        const worker = spyOn(warmup, "runSessionWarmupWorker").mockResolvedValue({
            failure: "worker-error",
            detail: "injected read failure",
        });
        let selected = 0;
        const run = () =>
            runCompartmentAgent({
                client: undefined,
                db,
                directory,
                sessionId: SESSION,
                boundarySnapshot: { ...snapshot, rawRangeFingerprint: "" },
                historianChunkTokens: 20_000,
                memoryEnabled: false,
                forceDrainQuota: true,
                onChunkSelected: () => {
                    selected++;
                    throw new Error("stop after chunk selection");
                },
            });
        try {
            for (let i = 0; i < 3; i++) await run();
            expect(worker).toHaveBeenCalledTimes(3);
            expect(selected).toBe(0);
            expect(rowsRead()).toBe(0);
            await run();
            expect(worker).toHaveBeenCalledTimes(3);
            expect(selected).toBe(1);
            expect(rowsRead()).toBe(237);
            clearRows();
            await run();
            expect(worker).toHaveBeenCalledTimes(4);
            expect(selected).toBe(1);
            expect(rowsRead()).toBe(0);
        } finally {
            worker.mockRestore();
        }
    });
});

it("defers competing reads and cancels a held read on the sixth pass", async () => {
    await withLargeV2History(async ({ path, historian, rowsRead }) => {
        type WorkerResult = Awaited<ReturnType<typeof warmup.runSessionWarmupWorker>>;
        const held = Promise.withResolvers<WorkerResult>();
        const cancelled = { failure: "stopped", detail: "held read stopped" } as const;
        let signal: AbortSignal | undefined;
        const worker = spyOn(warmup, "runSessionWarmupWorker").mockImplementation((_, options) => {
            signal = options.signal;
            return held.promise;
        });
        const read = () =>
            historian.read(path, SESSION, { kind: "ids", ordinals: [1] }, () => true);
        try {
            const first = read();
            expect(await read()).toEqual({ kind: "not-ready", reason: "read-outstanding" });
            for (let i = 0; i < 5; i++) historian.notePass(SESSION);
            expect(signal?.aborted).toBe(false);
            historian.notePass(SESSION);
            expect(signal?.aborted).toBe(true);
            expect(await first).toEqual({ kind: "not-ready", reason: "pass-cap" });
            expect(await read()).toEqual({ kind: "not-ready", reason: "read-outstanding" });
            expect(worker).toHaveBeenCalledTimes(1);
            expect(rowsRead()).toBe(0);
        } finally {
            held.resolve(cancelled);
            worker.mockRestore();
        }
    }, 879);
});

it("selects the same V2 historian range without reading host pages on the serving thread", async () => {
    await withLargeV2History(async ({ db, directory, snapshot, rowsRead, clearRows }) => {
        const expected = readSessionChunk(SESSION, 20_000, 1, 238, { captureInputDigests: true });
        expect(expected.text).not.toBe("");
        expect(rowsRead()).toBe(237);
        clearRows();

        const selected: Array<{ start: number; end: number }> = [];
        await runCompartmentAgent({
            client: undefined,
            db,
            directory,
            sessionId: SESSION,
            boundarySnapshot: { ...snapshot, rawRangeFingerprint: "" },
            historianChunkTokens: 20_000,
            memoryEnabled: false,
            forceDrainQuota: true,
            onChunkSelected: (range) => {
                selected.push(range);
                throw new Error("stop after chunk selection");
            },
        });
        expect(selected).toEqual([{ start: expected.startIndex, end: expected.endIndex }]);
        expect(rowsRead()).toBe(0);
    });
});
