import { expect, it, jest, spyOn } from "bun:test";
import { once } from "node:events";
import { join } from "node:path";
import { Worker } from "node:worker_threads";
import {
    contextStore,
    fixture,
    messageId,
    SESSION,
} from "../../features/magic-context/__tests__/host-stalls.fixture";
import { acquireCompartmentLease } from "../../features/magic-context/compartment-lease";
import {
    appendCompartments,
    getCompartments,
} from "../../features/magic-context/compartment-storage";
import {
    getMemoryById,
    insertMemory,
    setMemoryClassification,
} from "../../features/magic-context/memory/storage-memory";
import { closeDatabase, openDatabase } from "../../features/magic-context/storage-db";
import * as logger from "../../shared/logger";
import { Database } from "../../shared/sqlite";
import { createCtxMemoryTools } from "../../tools/ctx-memory/tools";
import { createV2RawMessageProvider, createV2RawMessageReader } from "../../v2/hooks/store";
import { V2StoreReader, V2StoreReaderPool } from "../../v2/store-reader";
import { getActiveCompartmentRun, startCompartmentAgent } from "./compartment-runner";
import { runCompartmentAgent } from "./compartment-runner-incremental";
import type { HiddenCompletionExecutor } from "./compartment-runner-types";
import { isHostUnservedRow, snapTerminalCompartmentToServedRow } from "./host-served-rows";
import { createLiveSessionState } from "./live-session-state";
import * as boundary from "./protected-tail-boundary";
import {
    type ProtectedTailBoundarySnapshot,
    validateBoundarySnapshot,
} from "./protected-tail-boundary";
import {
    createV2HistorianReader,
    decodeHistorianChunk,
    type HistorianRead,
    type HistorianReply,
    type V2HistorianReader,
} from "./raw-historian-read";
import { readV2Historian } from "./raw-historian-worker-read";
import * as warmup from "./raw-ordinal-warmup";
import * as rawHistory from "./read-session-chunk";
import {
    readRawSessionMessageRange,
    readSessionChunk,
    setBoundedRawMessageProvider,
} from "./read-session-chunk";
import { computeRawRangeFingerprint } from "./read-session-true-raw-tokens";
import { runCompartmentPhase } from "./transform-compartment-phase";
import { runManagedWrapup } from "./wrapup-orchestrator";

async function withLargeV2History(
    check: (setup: {
        db: Database;
        raw: Database;
        directory: string;
        path: string;
        historian: V2HistorianReader;
        snapshot: ProtectedTailBoundarySnapshot;
        rowsRead: () => number;
        pageSpans: () => Array<[number, number]>;
        clearRows: () => void;
    }) => Promise<void>,
    seed?: number,
    count = 240,
    registered = false,
) {
    const f = fixture();
    const path = join(f.dir, "host.db");
    const raw = new Database(path);
    const dbPath = join(f.dir, "context.db");
    const db = registered ? openDatabase(dbPath) : contextStore(dbPath);
    if (!db) throw new Error("Could not open the fixture context store");
    const pool = new V2StoreReaderPool();
    const historian = createV2HistorianReader();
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
            for (let i = 1; i <= count; i++) {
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
            protectedTailStart: count - 2,
            protectedTailStartMessageId: messageId(count - 3),
            eligibleEndOrdinal: count - 2,
            eligibleEndMessageId: messageId(count - 4),
            rawMessageCountAtTrigger: count + 1,
            rawLastMessageIdAtTrigger: messageId(count),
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
                readRawSessionMessageRange(SESSION, 1, count - 3),
                1,
                count - 2,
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
            pageSpans: () => page.mock.calls.map(([, after, , through]) => [after + 1, through]),
        });
    } finally {
        page.mockRestore();
        unregister();
        await historian.stop();
        pool.close();
        if (registered) await closeDatabase();
        else db.close();
        raw.close();
        f.cleanup();
    }
}

function request(
    snapshot: HistorianRead["snapshot"],
    args: HistorianRead["args"] = [100, 1, 5],
): HistorianRead {
    return { kind: "validated-chunk", snapshot, offset: snapshot.offset, args };
}

it("validates a V2 historian boundary without reading host pages on the serving thread", async () => {
    await withLargeV2History(async ({ db, path, historian, snapshot, rowsRead, clearRows }) => {
        expect(validateBoundarySnapshot({ db, snapshot })).toEqual({ ok: true });
        expect(rowsRead()).toBe(237);
        clearRows();

        expect(await historian.read(path, SESSION, request(snapshot), () => true)).toHaveProperty(
            "chunk",
        );
        expect(rowsRead()).toBe(0);
    });
});

it("refuses a worker reply of the wrong kind", async () => {
    await withLargeV2History(async ({ path, snapshot, historian }) => {
        const worker = spyOn(warmup, "runSessionWarmupWorker").mockResolvedValue({
            v2Historian: JSON.stringify({ kind: "unexpected", chunk: {} }),
        });
        try {
            const reply = await historian.read(path, SESSION, request(snapshot), () => true);
            expect(reply).toEqual({ kind: "not-ready", reason: "worker-failed", cause: "crash" });
        } finally {
            worker.mockRestore();
        }
    }, 17);
});

it("answers an ordinal zero boundary check like the synchronous reader", async () => {
    await withLargeV2History(async ({ db, snapshot, path, historian }) => {
        const empty = { ...snapshot, rawMessageCountAtTrigger: 0, rawLastMessageIdAtTrigger: null };
        const expected = validateBoundarySnapshot({ db, snapshot: empty });
        const reply = await historian.read(path, SESSION, request(empty), () => true);
        expect(reply.kind === "validated-chunk" && "chunk" in reply ? { ok: true } : reply).toEqual(
            expected,
        );
    }, 17);
});

it("validates a backlog of 5,000 rows without a serving-thread read", async () => {
    await withLargeV2History(
        async ({ path, historian, snapshot, rowsRead }) => {
            expect(
                await historian.read(path, SESSION, request(snapshot), () => true),
            ).toHaveProperty("chunk");
            expect(rowsRead()).toBe(0);
        },
        17,
        4999,
    );
});

it("preserves served boundaries, filtered noise and tool expansion in worker chunks", async () => {
    await withLargeV2History(async ({ raw, path, historian, snapshot, clearRows, rowsRead }) => {
        const chunk = async (start: number, end: number, expandTools = {}) => {
            const options = { expandTools };
            const expected = readSessionChunk(SESSION, 20_000, start, end, options);
            clearRows();
            const reply = await historian.read(
                path,
                SESSION,
                request({ ...snapshot, rawRangeFingerprint: "" }, [20_000, start, end, options]),
                () => true,
            );
            expect(rowsRead()).toBe(0);
            if (!("chunk" in reply)) throw new Error(JSON.stringify(reply));
            const actual = decodeHistorianChunk(reply.chunk);
            expect(actual).toEqual(expected);
            expect(actual.lines.map(isHostUnservedRow)).toEqual(
                expected.lines.map(isHostUnservedRow),
            );
            expect(actual.filteredNoiseLines?.map(isHostUnservedRow)).toEqual(
                expected.filteredNoiseLines?.map(isHostUnservedRow),
            );
            return { expected, actual };
        };
        const expanded = await chunk(1, 19, { read: "Custom file ${input.filePath}" });
        expect(expanded.actual.text).toContain("Custom file fixture-17.txt");
        const terminal = [{ startMessage: 1, endMessage: 2, endMessageId: "instruction" }];
        const boundary = snapTerminalCompartmentToServedRow(terminal, expanded.expected.lines);
        expect(boundary.compartments[0]?.endMessageId).toBe(messageId(1));
        expect(snapTerminalCompartmentToServedRow(terminal, expanded.actual.lines)).toEqual(
            boundary,
        );
        raw.prepare("UPDATE session_message SET data = ? WHERE id = 'instruction'").run(
            '{"content":[]}',
        );
        const noise = await chunk(2, 3);
        expect(noise.actual.filteredNoiseLines).toEqual([{ ordinal: 2, messageId: "instruction" }]);
        expect(noise.actual.filteredNoiseLines?.map(isHostUnservedRow)).toEqual([true]);
    }, 17);
});

for (const staleAgain of [false, true]) {
    it(`refreshes a stale trigger and ${staleAgain ? "falls back in the same run" : "retries in the worker"}`, async () => {
        await withLargeV2History(async ({ db, raw, directory, snapshot, historian, rowsRead }) => {
            const trace = spyOn(logger, "sessionLog");
            const original = historian.read;
            const read = spyOn(historian, "read").mockImplementation(async (...args) => {
                if (staleAgain && read.mock.calls.length === 2)
                    raw.prepare(
                        "DELETE FROM session_message WHERE session_id = ? AND seq >= 400",
                    ).run(SESSION);
                return original(...args);
            });
            const safeBoundary = { ...snapshot, protectedTailStart: 19, eligibleEndOrdinal: 19 };
            const refresh = spyOn({ refresh: () => snapshot }, "refresh")
                .mockReturnValueOnce(snapshot)
                .mockReturnValue(safeBoundary);
            const selected: Array<{ start: number; end: number }> = [];
            try {
                await runCompartmentAgent({
                    client: undefined,
                    db,
                    directory,
                    sessionId: SESSION,
                    boundarySnapshot: { ...snapshot, rawLastMessageIdAtTrigger: "previous-tail" },
                    historianChunkTokens: 20_000,
                    memoryEnabled: false,
                    forceDrainQuota: true,
                    refreshBoundarySnapshot: refresh,
                    onChunkSelected: (range) => {
                        selected.push(range);
                        throw new Error("stop at selection");
                    },
                });
                expect(getCompartments(db, SESSION)).toEqual([]);
                expect(refresh).toHaveBeenCalledTimes(staleAgain ? 2 : 1);
                expect(read).toHaveBeenCalledTimes(2);
                expect(selected).toHaveLength(1);
                if (staleAgain) {
                    expect(selected[0]?.end).toBeLessThan(safeBoundary.protectedTailStart);
                    expect(rowsRead()).toBeGreaterThan(0);
                } else expect(rowsRead()).toBe(0);
                expect(
                    trace.mock.calls.some(([, line]) =>
                        String(line).includes("off-thread read deferred"),
                    ),
                ).toBe(false);
            } finally {
                read.mockRestore();
                trace.mockRestore();
            }
        }, 17);
    });
}

it("records a run disposed before its worker read as a noop", async () => {
    await withLargeV2History(async ({ db, directory, snapshot, historian, rowsRead }) => {
        const read = spyOn(historian, "read");
        let checkedAtEntry = false;
        try {
            await runCompartmentAgent({
                client: undefined,
                db,
                directory,
                sessionId: SESSION,
                boundarySnapshot: snapshot,
                historianChunkTokens: 20_000,
                memoryEnabled: false,
                forceDrainQuota: true,
                isHistorianInstanceDisposed: () => {
                    if (checkedAtEntry) return true;
                    checkedAtEntry = true;
                    return false;
                },
            });
            expect(rowsRead()).toBe(0);
            expect(read).not.toHaveBeenCalled();
            expect(db.prepare("SELECT status, failure_reason FROM historian_runs").all()).toEqual([
                { status: "noop", failure_reason: "hidden_instance_disposed" },
            ]);
        } finally {
            read.mockRestore();
        }
    }, 17);
});

it("records a committed publication as success if a post-commit step disposes and throws", async () => {
    await withLargeV2History(async ({ db, directory, snapshot }) => {
        const holder = "dispose-after-commit";
        expect(acquireCompartmentLease(db, SESSION, holder)).not.toBeNull();
        let disposed = false;
        let range: { start: number; end: number } | undefined;
        const executor: HiddenCompletionExecutor = {
            capabilities: { tools: false, harness: "opencode2" },
            open: async () => ({ id: "historian-child" }),
            attempt: async () => {},
            collect: async () => {
                if (!range) throw new Error("No selected range");
                const { start, end } = range;
                return {
                    text: `<output><compartment start="${start}" end="${end}" title="Review notes"><p1>The review collects project requirements and implementation details.</p1></compartment><unprocessed_from>${end + 1}</unprocessed_from></output>`,
                    reasoning: null,
                    lengthCapped: false,
                    usage: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
                };
            },
            close: async () => {},
        };
        await runCompartmentAgent({
            client: undefined,
            db,
            directory,
            sessionId: SESSION,
            boundarySnapshot: snapshot,
            historianChunkTokens: 20_000,
            memoryEnabled: false,
            forceDrainQuota: true,
            forceKeepLastCompartment: true,
            compartmentLeaseHolderId: holder,
            hiddenCompletionExecutor: executor,
            isHistorianInstanceDisposed: () => disposed,
            onChunkSelected: (selected) => {
                range = selected;
            },
            onCompartmentStatePublished: () => {
                disposed = true;
                throw new Error("disposed after publication");
            },
        });
        expect(getCompartments(db, SESSION)).toHaveLength(1);
        expect(disposed).toBe(true);
        expect(db.prepare("SELECT status FROM historian_runs").all()).toEqual([
            { status: "success" },
        ]);
    }, 17);
});

it("matches synchronous chunk text, ordinals and digests across generated V2 stores", async () => {
    for (const seed of Array.from({ length: 20 }, (_, i) => 17 + i * 53)) {
        await withLargeV2History(async ({ db, snapshot, path, historian, rowsRead, clearRows }) => {
            for (const changed of [
                { ...snapshot, rawLastMessageIdAtTrigger: "previous-tail" },
                { ...snapshot, rawRangeFingerprint: `${snapshot.rawRangeFingerprint}!` },
            ]) {
                const expected = validateBoundarySnapshot({ db, snapshot: changed });
                expect(expected.ok).toBe(false);
                clearRows();
                expect(await historian.read(path, SESSION, request(changed), () => true)).toEqual({
                    kind: "validated-chunk",
                    result: expected,
                });
                expect(rowsRead()).toBe(0);
            }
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
                    request(snapshot, [tokens, start, end, options]),
                    () => true,
                );
                if (!("chunk" in reply))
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
            appendCompartments(db, SESSION, [
                {
                    sequence: 1,
                    startMessage: 1,
                    endMessage: 1,
                    startMessageId: messageId(1),
                    endMessageId: messageId(1),
                    title: "Prior history",
                    content: "An earlier summary.",
                },
            ]);
            const resumed = {
                ...snapshot,
                offset: 2,
                offsetMessageId: "instruction",
                rawRangeFingerprint: computeRawRangeFingerprint(
                    readRawSessionMessageRange(SESSION, 2, snapshot.eligibleEndOrdinal - 1),
                    2,
                    snapshot.eligibleEndOrdinal,
                ),
            };
            expect(validateBoundarySnapshot({ db, snapshot: resumed })).toEqual({ ok: true });
            const expected = readSessionChunk(SESSION, 200, 2, 39);
            clearRows();
            const reply = await historian.read(
                path,
                SESSION,
                request(resumed, [200, 2, 39]),
                () => true,
            );
            expect("chunk" in reply ? decodeHistorianChunk(reply.chunk) : reply).toEqual(expected);
            expect(rowsRead()).toBe(0);
        }, seed);
    }
    // Twenty stores, each read by a worker thread. A busy CI runner has needed
    // more than 30 s for them.
}, 180_000);

for (const write of ["edit", "append", "revert", "other session"] as const) {
    for (const order of ["before request", "during snapshot", "after reply"] as const) {
        it(`handles ${write} ${order} without deferring publication`, async () => {
            await withLargeV2History(async ({ db, raw, directory, snapshot, historian }) => {
                raw.exec("PRAGMA journal_mode = WAL");
                const holder = "forced-order";
                expect(acquireCompartmentLease(db, SESSION, holder)).not.toBeNull();
                const mutate = () => {
                    if (write === "edit")
                        raw.prepare("UPDATE session_message SET data = ? WHERE id = ?").run(
                            '{"text":"Edited source"}',
                            messageId(17),
                        );
                    else if (write === "revert")
                        raw.prepare("DELETE FROM session_message WHERE id = ?").run(messageId(17));
                    else
                        raw.prepare(
                            "INSERT INTO session_message VALUES ('new-tail', ?, 'user', 1000, 1000, ?)",
                        ).run(
                            write === "append" ? SESSION : "another-session",
                            '{"text":"New tail"}',
                        );
                };
                const refresh = () => {
                    const next = { ...snapshot };
                    const rows = readRawSessionMessageRange(SESSION, 1, 300);
                    const id = (ordinal: number) => rows[ordinal - 1]?.id ?? null;
                    next.rawMessageCountAtTrigger = rows.length;
                    next.rawLastMessageIdAtTrigger = id(rows.length);
                    next.protectedTailStartMessageId = id(next.protectedTailStart);
                    next.eligibleEndMessageId = id(next.eligibleEndOrdinal - 1);
                    next.rawRangeFingerprint = computeRawRangeFingerprint(
                        rows.slice(0, next.eligibleEndOrdinal - 1),
                        1,
                        next.eligibleEndOrdinal,
                    );
                    return next;
                };
                let requests = 0;
                let written = false;
                let selected: { start: number; end: number } | undefined;
                const writeOnce = () => {
                    if (written) return;
                    written = true;
                    mutate();
                };
                const original = historian.read;
                const read = spyOn(historian, "read").mockImplementation(async (...args) => {
                    requests++;
                    if (order === "before request") writeOnce();
                    if (order === "during snapshot") {
                        const gate = new Int32Array(new SharedArrayBuffer(4));
                        const thread = new Worker(
                            new URL("./raw-historian-snapshot-worker.fixture.ts", import.meta.url),
                            {
                                workerData: {
                                    path: args[0],
                                    sessionId: args[1],
                                    request: args[2],
                                    barrier: gate.buffer,
                                },
                            },
                        );
                        const result = Promise.withResolvers<HistorianReply>();
                        thread.once("error", result.reject);
                        thread.once("exit", () =>
                            result.reject(new Error("Worker exited without a reply")),
                        );
                        thread.on(
                            "message",
                            (
                                message:
                                    | { kind: "snapshot-open" }
                                    | { kind: "reply"; reply: HistorianReply }
                                    | { kind: "error"; error: string },
                            ) => {
                                if (message.kind === "reply") result.resolve(message.reply);
                                else if (message.kind === "error")
                                    result.reject(new Error(message.error));
                                else {
                                    try {
                                        writeOnce();
                                    } catch (error) {
                                        result.reject(error);
                                    } finally {
                                        Atomics.store(gate, 0, 1);
                                        Atomics.notify(gate, 0);
                                    }
                                }
                            },
                        );
                        try {
                            return await result.promise;
                        } finally {
                            await thread.terminate();
                        }
                    }
                    const response = await original(...args);
                    if (order === "after reply") writeOnce();
                    return response;
                });
                const log = spyOn(logger, "sessionLog");
                const executor: HiddenCompletionExecutor = {
                    capabilities: { tools: false, harness: "opencode2" },
                    open: async () => ({ id: "historian-child" }),
                    attempt: async () => {},
                    collect: async () => {
                        if (!selected) throw new Error("No selected range");
                        const { start, end } = selected;
                        return {
                            text: `<output><compartment start="${start}" end="${end}" title="Review notes"><p1>The review collects project requirements and implementation details.</p1></compartment><unprocessed_from>${end + 1}</unprocessed_from></output>`,
                            reasoning: null,
                            lengthCapped: false,
                            usage: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
                        };
                    },
                    close: async () => {},
                };
                try {
                    await runCompartmentAgent({
                        client: undefined,
                        db,
                        directory,
                        sessionId: SESSION,
                        boundarySnapshot: snapshot,
                        refreshBoundarySnapshot: refresh,
                        historianChunkTokens: 20_000,
                        memoryEnabled: false,
                        forceDrainQuota: true,
                        forceKeepLastCompartment: true,
                        compartmentLeaseHolderId: holder,
                        hiddenCompletionExecutor: executor,
                        onChunkSelected: (range) => {
                            selected = range;
                        },
                    });
                    expect(written).toBe(true);
                    expect(selected).toBeDefined();
                    expect(selected?.end).toBeGreaterThanOrEqual(18);
                    expect(
                        log.mock.calls.some(([, line]) =>
                            String(line).includes("off-thread read deferred"),
                        ),
                    ).toBe(false);
                    const stops =
                        order !== "before request" && (write === "edit" || write === "revert");
                    expect(getCompartments(db, SESSION)).toHaveLength(stops ? 0 : 1);
                    expect(requests).toBe(
                        order === "before request" && (write === "edit" || write === "revert")
                            ? 2
                            : 1,
                    );
                    if (stops)
                        expect(
                            log.mock.calls.some(([, line]) =>
                                /input_changed|boundary disappeared/.test(String(line)),
                            ),
                        ).toBe(true);
                } finally {
                    log.mockRestore();
                    read.mockRestore();
                }
            }, 17);
        });
    }
}

it("sends the current compartment offset when the trigger offset is stale", async () => {
    await withLargeV2History(async ({ db, directory, snapshot, historian }) => {
        appendCompartments(db, SESSION, [
            {
                sequence: 1,
                startMessage: 1,
                endMessage: 1,
                startMessageId: messageId(1),
                endMessageId: messageId(1),
                title: "Prior history",
                content: "An earlier summary.",
            },
        ]);
        const read = spyOn(historian, "read");
        try {
            await runCompartmentAgent({
                client: undefined,
                db,
                directory,
                sessionId: SESSION,
                boundarySnapshot: snapshot,
                historianChunkTokens: 20_000,
                memoryEnabled: false,
                forceDrainQuota: true,
                refreshBoundarySnapshot: () => null,
            });
            expect(
                read.mock.calls.map(([, , input]) => [input.snapshot.offset, input.offset]),
            ).toEqual([[1, 2]]);
            expect(db.prepare("SELECT status, failure_reason FROM historian_runs").all()).toEqual([
                { status: "noop", failure_reason: "stale_snapshot" },
            ]);
        } finally {
            read.mockRestore();
        }
    }, 17);
});

it.each([
    ["ID", "end_message_id", messageId(2)],
    ["ordinal", "end_message", 2],
] as const)("rejects a chunk if the published end %s moves while the worker reads", async (_name, field, value) => {
    await withLargeV2History(async ({ db, directory, snapshot, historian, rowsRead }) => {
        appendCompartments(db, SESSION, [
            {
                sequence: 1,
                startMessage: 1,
                endMessage: 1,
                startMessageId: messageId(1),
                endMessageId: messageId(1),
                title: "Prior history",
                content: "An earlier summary.",
            },
        ]);
        const original = historian.read;
        const log = spyOn(logger, "sessionLog");
        let moved = false;
        const read = spyOn(historian, "read").mockImplementation(async (...args) => {
            const result = await original(...args);
            if (result.kind === "validated-chunk" && "chunk" in result) {
                db.prepare(`UPDATE compartments SET ${field} = ? WHERE session_id = ?`).run(
                    value,
                    SESSION,
                );
                moved = true;
            }
            return result;
        });
        let selected = false;
        try {
            await runCompartmentAgent({
                client: undefined,
                db,
                directory,
                sessionId: SESSION,
                boundarySnapshot: { ...snapshot, offset: 2, rawRangeFingerprint: "" },
                historianChunkTokens: 20_000,
                memoryEnabled: false,
                forceDrainQuota: true,
                onChunkSelected: () => {
                    selected = true;
                    throw new Error("stale chunk selected");
                },
            });
            expect(moved).toBe(true);
            expect(selected).toBe(false);
            expect(rowsRead()).toBe(0);
            expect(db.prepare("SELECT status, failure_reason FROM historian_runs").all()).toEqual([
                { status: "noop", failure_reason: "source-changed" },
            ]);
            expect(
                log.mock.calls.filter(([, line]) => String(line).includes("reason=source-changed")),
            ).toEqual([[SESSION, "historian: off-thread read deferred reason=source-changed"]]);
        } finally {
            log.mockRestore();
            read.mockRestore();
        }
    }, 17);
});

it("stops validation between pages when the worker is cancelled", async () => {
    const messagePage = V2StoreReader.prototype.messagePage;
    await withLargeV2History(async ({ path, snapshot }) => {
        const cancel = new Int32Array(new SharedArrayBuffer(4));
        const page = spyOn(V2StoreReader.prototype, "messagePage").mockImplementation(function (
            this: V2StoreReader,
            ...args
        ) {
            const result = messagePage.apply(this, args);
            Atomics.store(cancel, 0, 1);
            return result;
        });
        try {
            expect(() => readV2Historian(path, SESSION, request(snapshot), cancel)).toThrow(
                "Historian read stopped",
            );
            expect(page).toHaveBeenCalledTimes(1);
        } finally {
            page.mockRestore();
        }
    }, 17);
});

it("sets a 20-second result deadline on validation", async () => {
    await withLargeV2History(async ({ path, snapshot, historian }) => {
        const worker = spyOn(warmup, "runSessionWarmupWorker").mockImplementation(
            async (_, options) => {
                expect(options.resultMs).toBe(20_000);
                return { failure: "no-result", detail: "deadline reached" };
            },
        );
        try {
            expect(await historian.read(path, SESSION, request(snapshot), () => true)).toEqual({
                kind: "not-ready",
                reason: "worker-failed",
                cause: "deadline",
            });
            expect(worker).toHaveBeenCalledTimes(1);
            expect(worker.mock.calls[0]?.[1].resultMs).toBe(20_000);
        } finally {
            worker.mockRestore();
        }
    }, 17);
});

it("bounds the rows materialized for a worker chunk", async () => {
    await withLargeV2History(
        async ({ path, historian, snapshot, rowsRead }) => {
            expect(
                await historian.read(path, SESSION, request(snapshot, [100, 1, 4098]), () => true),
            ).toEqual({ kind: "not-ready", reason: "worker-failed", cause: "row-limit" });
            expect(rowsRead()).toBe(0);
        },
        17,
        4097,
    );
});

it("bounds the converted bytes materialized for a worker chunk", async () => {
    const messagePage = V2StoreReader.prototype.messagePage;
    await withLargeV2History(async ({ path, snapshot, historian }) => {
        const payload = "a".repeat(12 * 1024 * 1024);
        const page = spyOn(V2StoreReader.prototype, "messagePage").mockImplementation(function (
            this: V2StoreReader,
            ...args
        ) {
            return messagePage.apply(this, args).map((row) => ({
                ...row,
                data: { ...row.data, content: [{ type: "reasoning", text: payload }] },
            }));
        });
        const input = request({ ...snapshot, rawRangeFingerprint: "" }, [100, 1, 24]);
        const worker = spyOn(warmup, "runSessionWarmupWorker").mockImplementation(async () => {
            try {
                return { v2Historian: readV2Historian(path, SESSION, input).payload };
            } catch (error) {
                if (
                    !(error instanceof Error) ||
                    !("code" in error) ||
                    typeof error.code !== "string"
                )
                    throw error;
                return { failure: "worker-error", detail: error.message, code: error.code };
            }
        });
        try {
            expect(() => readV2Historian(path, SESSION, input)).toThrow(
                "Historian read exceeds its byte limit",
            );
            expect(await historian.read(path, SESSION, input, () => true)).toEqual({
                kind: "not-ready",
                reason: "worker-failed",
                cause: "byte-limit",
            });
        } finally {
            worker.mockRestore();
            page.mockRestore();
        }
    }, 17);
});

it("accepts a worker validation when another session writes before use", async () => {
    await withLargeV2History(async ({ historian, path, raw, snapshot, rowsRead }) => {
        const run = warmup.runSessionWarmupWorker;
        const spy = spyOn(warmup, "runSessionWarmupWorker").mockImplementation(async (...args) => {
            const result = await run(...args);
            raw.exec(
                `INSERT INTO session_message VALUES ('unrelated', 'another-session', 'user', 1, 1, '{}')`,
            );
            return result;
        });
        try {
            expect(
                await historian.read(path, SESSION, request(snapshot), () => true),
            ).toHaveProperty("chunk");
            expect(rowsRead()).toBe(0);
        } finally {
            spy.mockRestore();
        }
    }, 491);
});

it("bounds a worker reply before transferring it", async () => {
    await withLargeV2History(async ({ raw, path, historian, snapshot, rowsRead }) => {
        const update = raw.prepare("UPDATE session_message SET id = ? WHERE id = ?");
        const text = "x".repeat(600_000);
        raw.transaction(() => {
            for (let i = 1; i <= 8; i++) update.run(`${i}-${text}`, messageId(i));
        })();
        const result = await historian.read(
            path,
            SESSION,
            request({ ...snapshot, rawRangeFingerprint: "" }, [20_000, 1, 12]),
            () => true,
        );
        expect(result).toEqual({ kind: "not-ready", reason: "worker-failed", cause: "reply-size" });
        expect(rowsRead()).toBe(0);
    }, 707);
});

it.each([
    "worker",
    "fallback",
    "foreground",
    "disposal",
    "undo",
    "first send",
    "repair send",
    "busy editor",
    "edited before the editor",
] as const)("historian start uses current inputs: %s", async (mode) => {
    await withLargeV2History(
        async ({ db, raw, directory, snapshot, historian }) => {
            const own = "git:own";
            const peer = "git:peer";
            const sharedText = "Use the shared guide for all review decisions.";
            const twoPass = mode === "busy editor" || mode === "edited before the editor";
            const privateCase = mode === "first send" || mode === "repair send" || twoPass;
            if (privateCase) {
                db.exec(`INSERT INTO workspaces (id, name, share_categories, created_at, updated_at)
                    VALUES (1, 'review', '["CONSTRAINTS"]', 1, 1);
                    INSERT INTO workspace_members (workspace_id, project_path, display_name, display_path, added_at)
                    VALUES (1, 'git:own', 'Own', '/own', 1), (1, 'git:peer', 'Peer', '/peer', 1);`);
            }
            const memory = insertMemory(db, {
                projectPath: privateCase ? peer : own,
                category: "CONSTRAINTS",
                content: sharedText,
            });
            setMemoryClassification(db, memory.id, { shareable: true, importance: 90 });
            const messages = readRawSessionMessageRange(SESSION, 1, 1);
            if (mode === "worker") {
                appendCompartments(db, SESSION, [
                    {
                        sequence: 1,
                        startMessage: 1,
                        endMessage: 1,
                        startMessageId: messages[0].id,
                        endMessageId: messages[0].id,
                        title: "Earlier history",
                        content: "This paragraph is already summarized.",
                    },
                ]);
            }
            const read = warmup.runSessionWarmupWorker;
            const foreground = new AbortController();
            const disposal = new AbortController();
            let stopped = false;
            let undo = false;
            let validationSawUndo = false;
            const validate = boundary.validateBoundarySnapshot;
            const validation = spyOn(boundary, "validateBoundarySnapshot").mockImplementation(
                (args) => {
                    validationSawUndo ||= undo;
                    return validate(args);
                },
            );
            const worker = spyOn(warmup, "runSessionWarmupWorker").mockImplementation(
                async (input, options) => {
                    if (
                        "historianStart" in input &&
                        (mode === "foreground" || mode === "disposal")
                    ) {
                        const { signal } = options;
                        return await new Promise((resolve) => {
                            signal?.addEventListener(
                                "abort",
                                () => {
                                    stopped = true;
                                    resolve({ failure: "stopped", detail: "fixture cancellation" });
                                },
                                { once: true },
                            );
                            queueMicrotask(() =>
                                (mode === "foreground" ? foreground : disposal).abort(),
                            );
                        });
                    }
                    if ("historianStart" in input && mode === "fallback") {
                        return { failure: "worker-error", detail: "fixture worker stopped" };
                    }
                    if ("historianStart" in input && mode === "undo" && !undo) {
                        undo = true;
                        raw.prepare("DELETE FROM session_message WHERE seq >= ?").run(
                            snapshot.eligibleEndOrdinal - 5,
                        );
                    }
                    return read(input, options);
                },
            );
            if (mode === "undo") for (let i = 0; i < 3; i++) historian.defer(SESSION);
            const prompts: string[] = [];
            let opens = 0;
            let start = 1;
            let end = 0;
            let busyReads = 0;
            const nativePrepare = db.prepare.bind(db);
            const prepare = spyOn(db, "prepare").mockImplementation((sql) => {
                if (
                    mode === "busy editor" &&
                    opens === 2 &&
                    /FROM memories\b[\s\S]*\bAND id IN \(/i.test(sql)
                ) {
                    busyReads++;
                    throw new Error("SQLITE_BUSY");
                }
                return nativePrepare(sql);
            });
            const executor: HiddenCompletionExecutor = {
                capabilities: { tools: false, harness: "opencode2" },
                open: async () => {
                    opens++;
                    if (
                        (mode === "first send" && opens === 1) ||
                        ((mode === "repair send" || mode === "edited before the editor") &&
                            opens === 2)
                    ) {
                        const { ctx_memory } = createCtxMemoryTools({
                            db,
                            resolveProjectPath: () => peer,
                        });
                        const result = await ctx_memory.execute(
                            { action: "update", ids: [memory.id], content: "Private replacement." },
                            { sessionID: "peer-edit", agent: "general", directory } as never,
                        );
                        expect(result).not.toContain("Error");
                        expect(getMemoryById(db, memory.id)?.shareable).toBe(0);
                    }
                    return { id: "historian-child" };
                },
                attempt: async (_, { body }) => {
                    if (Array.isArray(body.parts)) prompts.push(body.parts[0]?.text ?? "");
                },
                collect: async () => ({
                    text: twoPass
                        ? `<output><compartment start="${start}" end="${end}" title="Review notes"><p1>Preserved draft.</p1></compartment><unprocessed_from>${end + 1}</unprocessed_from></output>`
                        : mode === "repair send"
                          ? `Invalid draft: ${sharedText}`
                          : "",
                    lengthCapped: false,
                    usage: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
                }),
                close: async () => {},
            };
            try {
                const holder = twoPass ? "two-pass-test" : undefined;
                if (holder) expect(acquireCompartmentLease(db, SESSION, holder)).not.toBeNull();
                await runCompartmentAgent({
                    client: undefined,
                    db,
                    directory,
                    sessionId: SESSION,
                    boundarySnapshot: snapshot,
                    historianChunkTokens: 20_000,
                    historianTwoPass: twoPass,
                    memoryProjectPath: own,
                    forceDrainQuota: true,
                    forceKeepLastCompartment: twoPass,
                    compartmentLeaseHolderId: holder,
                    hiddenCompletionExecutor: executor,
                    historianForeground: foreground.signal,
                    historianDisposalSignal: disposal.signal,
                    onChunkSelected: (chunk) => {
                        start = chunk.start;
                        end = chunk.end;
                    },
                });
                const reads = prepare.mock.calls.filter(([sql]) =>
                    /SELECT\s+(?:\*|[^;]*\bcontent\b)[^;]*\bFROM\s+(?:compartments|memories)\b/i.test(
                        sql,
                    ),
                );
                if (mode === "worker") expect(reads).toHaveLength(0);
                if (mode === "fallback") expect(prompts[0]?.includes(sharedText)).toBe(true);
                if (mode === "foreground") {
                    expect(stopped).toBe(true);
                    expect(prompts[0]).toContain(sharedText);
                    expect(reads).toHaveLength(2);
                }
                if (mode === "disposal") {
                    expect(stopped).toBe(true);
                    expect(prompts).toHaveLength(0);
                    expect(reads).toHaveLength(0);
                }
                if (mode === "undo") {
                    expect(undo).toBe(true);
                    expect(validationSawUndo).toBe(true);
                    expect(end).toBeLessThan(snapshot.eligibleEndOrdinal - 5);
                }
                if (mode === "first send") {
                    expect(prompts).toHaveLength(1);
                    expect(prompts[0]?.includes(sharedText)).toBe(false);
                }
                if (mode === "repair send") {
                    expect(opens).toBe(2);
                    expect(prompts[0]).toContain(sharedText);
                    expect(prompts).toHaveLength(1);
                }
                // Either way the editor isn't called, and the summary that was
                // already paid for is stored.
                if (twoPass) {
                    expect(opens).toBe(2);
                    expect(busyReads > 0).toBe(mode === "busy editor");
                    expect(prompts).toHaveLength(1);
                    expect(prompts[0]).toContain(sharedText);
                    const rows = getCompartments(db, SESSION);
                    expect(rows.map((row) => row.title)).toEqual(["Review notes"]);
                    expect(rows[0]?.content ?? "").toContain("Preserved draft.");
                }
            } finally {
                prepare.mockRestore();
                worker.mockRestore();
                validation.mockRestore();
            }
        },
        17,
        240,
        true,
    );
});

it("a foreground join releases a wrapup startup read", async () => {
    await withLargeV2History(
        async ({ db, directory }) => {
            const { promise: waiting, resolve: markWaiting } = Promise.withResolvers<void>();
            const { promise: unblocked, resolve: release } = Promise.withResolvers<{
                failure: "stopped";
                detail: string;
            }>();
            const original = warmup.runSessionWarmupWorker;
            let aborted = false;
            const worker = spyOn(warmup, "runSessionWarmupWorker").mockImplementation(
                async (input, options) => {
                    if (!input.historianStart) return original(input, options);
                    options.signal?.addEventListener(
                        "abort",
                        () => {
                            aborted = true;
                            release({ failure: "stopped", detail: "foreground join" });
                        },
                        { once: true },
                    );
                    markWaiting();
                    return unblocked;
                },
            );
            const memory = "Retain this rule in the synchronous fallback.";
            insertMemory(db, {
                projectPath: "git:wrapup",
                category: "CONSTRAINTS",
                content: memory,
            });
            const prompts: string[] = [];
            const executor: HiddenCompletionExecutor = {
                capabilities: { tools: false, harness: "opencode2" },
                open: async () => ({ id: "wrapup-child" }),
                attempt: async (_, { body }) => {
                    if (Array.isArray(body.parts)) prompts.push(body.parts[0]?.text ?? "");
                },
                collect: async () => ({
                    text: "",
                    lengthCapped: false,
                    usage: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
                }),
                close: async () => {},
            };
            const run = runManagedWrapup(
                {
                    db,
                    directory,
                    client: undefined as never,
                    liveSessionState: createLiveSessionState(),
                    historianChunkTokens: 20_000,
                    contextLimit: 128_000,
                    executeThresholdPercentage: 65,
                    memoryEnabled: true,
                    autoPromote: false,
                    fallbackModels: [],
                    runMigration: false,
                    userMemoriesEnabled: false,
                    getNotificationParams: () => ({}),
                    hiddenCompletionExecutor: executor,
                    runCompartmentAgentForWrapup: (deps) =>
                        runCompartmentAgent({ ...deps, memoryProjectPath: "git:wrapup" }),
                },
                SESSION,
                { messagesToKeep: 2 },
            );
            try {
                await Promise.race([
                    waiting,
                    run.then((result) => {
                        throw new Error(result);
                    }),
                ]);
                const result = await runCompartmentPhase({
                    canRunCompartments: true,
                    fullFeatureMode: true,
                    sessionMeta: { compartmentInProgress: true },
                    contextUsage: { percentage: 97 },
                    boundaryContextLimit: 128_000,
                    boundaryExecuteThresholdPercentage: 65,
                    boundaryUsage: { percentage: 97, inputTokens: 124_000 },
                    boundaryUsageSource: "live",
                    db,
                    sessionId: SESSION,
                    resolvedSessionId: SESSION,
                    historianChunkTokens: 20_000,
                    historianTimeoutMs: 1_000,
                    skipAwaitForThisPass: true,
                    compartmentDirectory: directory,
                    messages: [],
                    coveredInstructions: [],
                    pendingCompartmentInjection: null,
                    deferredHistoryRefreshSessions: new Set(),
                });
                expect(aborted).toBe(true);
                expect(result.historianJoinTimedOut).not.toBe(true);
                expect(prompts[0]).toContain(memory);
            } finally {
                release({ failure: "stopped", detail: "fixture cleanup" });
                await run;
                worker.mockRestore();
            }
        },
        17,
        240,
        true,
    );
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

it("primes the published tail only when the historian run selects the fallback", async () => {
    await withLargeV2History(async ({ db, directory, snapshot, rowsRead, pageSpans }) => {
        appendCompartments(db, SESSION, [
            {
                sequence: 1,
                startMessage: 1,
                endMessage: 200,
                startMessageId: messageId(1),
                endMessageId: messageId(199),
                title: "Prior history",
                content: "An earlier summary.",
            },
        ]);
        const worker = spyOn(warmup, "runSessionWarmupWorker").mockResolvedValue({
            failure: "worker-error",
            detail: "injected read failure",
        });
        const counts: Array<number | null> = [];
        const readChunk = rawHistory.readSessionChunk;
        const read = spyOn(rawHistory, "readSessionChunk").mockImplementation((...args) => {
            counts.push(rawHistory.getCachedAbsoluteMessageCount(SESSION));
            return readChunk(...args);
        });
        const selected: number[] = [];
        const run = async () => {
            startCompartmentAgent({
                client: undefined,
                db,
                directory,
                sessionId: SESSION,
                boundarySnapshot: {
                    ...snapshot,
                    offset: 201,
                    offsetMessageId: messageId(200),
                    lastCompartmentEndMessageId: messageId(199),
                    rawRangeFingerprint: "",
                },
                historianChunkTokens: 20_000,
                memoryEnabled: false,
                forceDrainQuota: true,
                onChunkSelected: ({ start }) => {
                    selected.push(start);
                    throw new Error("stop after chunk selection");
                },
            });
            const active = getActiveCompartmentRun(SESSION);
            expect(active).toBeDefined();
            await active?.promise;
        };
        try {
            for (let i = 0; i < 3; i++) await run();
            expect(worker).toHaveBeenCalledTimes(3);
            expect(rowsRead()).toBe(0);
            expect(selected).toEqual([]);
            await run();
            expect(worker).toHaveBeenCalledTimes(3);
            expect(selected).toEqual([201]);
            expect(counts).toEqual([241]);
            expect(rowsRead()).toBe(38);
            expect(pageSpans()).toEqual([[200, 237]]);
        } finally {
            read.mockRestore();
            worker.mockRestore();
        }
    });
});

it("forget cancels a deleted session's queued read before dispatch", async () => {
    await withLargeV2History(async ({ path, snapshot, historian }) => {
        const entry = new URL("../../shared/reusable-worker.fixture.ts", import.meta.url);
        const holding = Promise.withResolvers<void>();
        const held = Promise.withResolvers<Worker>();
        const dispatched: string[] = [];
        const worker = spyOn(warmup, "runSessionWarmupWorker").mockImplementation(
            async ({ sessionId }, { scope, signal }) => {
                if (!scope) throw new Error("Expected a scoped worker");
                const job = scope.reuse(entry, {
                    workerData:
                        sessionId === SESSION
                            ? { shared: new SharedArrayBuffer(4) }
                            : { value: sessionId },
                });
                job.once("online", () => dispatched.push(sessionId));
                if (sessionId === SESSION) {
                    held.resolve(job);
                    job.once("message", () => holding.resolve());
                }
                const abort = () => void job.terminate();
                signal?.addEventListener("abort", abort, { once: true });
                try {
                    await once(job, "exit");
                    return { failure: "stopped", detail: "fixture finished" };
                } finally {
                    signal?.removeEventListener("abort", abort);
                }
            },
        );
        const first = historian.read(path, SESSION, request(snapshot), () => true);
        try {
            await holding.promise;
            const queued = historian.read(path, "deleted", request(snapshot), () => true);
            const signal = worker.mock.calls[1]?.[1].signal;
            expect(dispatched).toEqual([SESSION]);
            expect(signal?.aborted).toBe(false);
            historian.forget("deleted");
            expect(signal?.aborted).toBe(true);
            expect(await queued).toEqual({ kind: "not-ready", reason: "cancelled" });
            (await held.promise).postMessage({ read: true });
            await first;
            expect(dispatched).toEqual([SESSION]);
        } finally {
            await historian.stop();
            worker.mockRestore();
        }
    }, 17);
});

it("queues a competing session and cancels only the held session on its sixth pass", async () => {
    await withLargeV2History(async ({ path, snapshot, historian, rowsRead }) => {
        type WorkerResult = Awaited<ReturnType<typeof warmup.runSessionWarmupWorker>>;
        const held = Promise.withResolvers<WorkerResult>();
        const cancelled = { failure: "stopped", detail: "held read stopped" } as const;
        const signals: Array<AbortSignal | undefined> = [];
        const worker = spyOn(warmup, "runSessionWarmupWorker").mockImplementation((_, options) => {
            signals.push(options.signal);
            return held.promise;
        });
        const read = () => historian.read(path, SESSION, request(snapshot), () => true);
        try {
            const first = read();
            const competing = historian.read(path, "competing", request(snapshot), () => true);
            expect(worker).toHaveBeenCalledTimes(2);
            for (let i = 0; i < 5; i++) historian.notePass(SESSION);
            expect(signals[0]?.aborted).toBe(false);
            historian.notePass(SESSION);
            expect(signals[0]?.aborted).toBe(true);
            expect(signals[1]?.aborted).toBe(false);
            expect(await first).toEqual({ kind: "not-ready", reason: "pass-cap" });
            held.resolve(cancelled);
            await competing;
            expect(rowsRead()).toBe(0);
        } finally {
            held.resolve(cancelled);
            worker.mockRestore();
        }
    }, 879);
});

it("expires a queued request at 20 seconds while the first transport is held", async () => {
    await withLargeV2History(async ({ path, snapshot, historian }) => {
        type WorkerResult = Awaited<ReturnType<typeof warmup.runSessionWarmupWorker>>;
        const held = Promise.withResolvers<WorkerResult>();
        const signals: Array<AbortSignal | undefined> = [];
        const worker = spyOn(warmup, "runSessionWarmupWorker").mockImplementation((_, options) => {
            signals.push(options.signal);
            return held.promise;
        });
        jest.useFakeTimers();
        try {
            const first = historian.read(path, SESSION, request(snapshot), () => true);
            const queued = historian.read(path, "queued", request(snapshot), () => true);
            expect(worker).toHaveBeenCalledTimes(2);
            jest.advanceTimersByTime(19_999);
            expect(signals[1]?.aborted).toBe(false);
            jest.advanceTimersByTime(1);
            expect(signals[1]?.aborted).toBe(true);
            expect(await queued).toEqual({
                kind: "not-ready",
                reason: "worker-failed",
                cause: "deadline",
            });
            await first;
        } finally {
            held.resolve({ failure: "stopped", detail: "held read stopped" });
            jest.useRealTimers();
            worker.mockRestore();
        }
    }, 17);
});

it("aborts active validation when the historian reader stops", async () => {
    await withLargeV2History(async ({ path, snapshot, historian, rowsRead }) => {
        type WorkerResult = Awaited<ReturnType<typeof warmup.runSessionWarmupWorker>>;
        const held = Promise.withResolvers<WorkerResult>();
        const cancelled = { failure: "stopped", detail: "held read stopped" } as const;
        let signal: AbortSignal | undefined;
        const worker = spyOn(warmup, "runSessionWarmupWorker").mockImplementation((_, options) => {
            signal = options.signal;
            return held.promise;
        });
        try {
            const result = historian.read(path, SESSION, request(snapshot), () => true);
            expect(signal?.aborted).toBe(false);
            const stopping = historian.stop();
            expect(signal?.aborted).toBe(true);
            expect(await result).toEqual({ kind: "not-ready", reason: "cancelled" });
            held.resolve(cancelled);
            await stopping;
            expect(rowsRead()).toBe(0);
        } finally {
            held.resolve(cancelled);
            worker.mockRestore();
        }
    }, 17);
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
