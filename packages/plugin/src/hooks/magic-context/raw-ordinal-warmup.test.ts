/// <reference types="bun-types" />

import { Database as UnwrappedDatabase } from "bun:sqlite";
import { afterEach, describe, expect, it, jest, spyOn } from "bun:test";
import { existsSync } from "node:fs";
import { join } from "node:path";
import { Worker } from "node:worker_threads";
import { OPENCODE1_MESSAGE_PART_SCHEMA } from "../../features/magic-context/__tests__/opencode1-query-fixture";
import {
    __resetMessageIndexAsyncForTests,
    scheduleIncrementalIndex,
} from "../../features/magic-context/message-index-async";
import { Database } from "../../shared/sqlite";
import { createTestTempDir } from "../../shared/test-temp-dir";
import { getWorkerShutdownStats } from "../../shared/worker-shutdown";
import {
    getRawOrdinalWarmupFailures,
    prewarmRawSessionOrdinalsForDb,
    type RawOrdinalWarmupReply,
    resetRawSessionOrdinalWarmupsForTest,
    runSessionWarmupWorker,
    stopRawSessionOrdinalWarmups,
} from "./raw-ordinal-warmup";
import {
    countRawSessionMessageOrdinalsFromDb,
    getRawSessionSummaryEpoch,
    getRawSessionSummaryFullScansForTest,
    installRawSessionSummaryScan,
    isRawSessionSummaryWarm,
    type RawMessage,
    readRawSessionMessageByIdFromDb,
    resetRawSessionOrdinalJsonRowsReadForTest,
    scanRawSessionSummaryRows,
} from "./read-session-raw";

const SESSION = "ses-warmup";
const OLD_COUNT = `SELECT COUNT(*) AS count FROM message
    WHERE session_id = ?
      AND NOT (CASE WHEN json_valid(data) = 1 THEN COALESCE(json_extract(data, '$.summary'), 0) ELSE 0 END = 1
               AND CASE WHEN json_valid(data) = 1 THEN COALESCE(json_extract(data, '$.finish'), '') ELSE '' END = 'stop')
      AND (time_created < ? OR (time_created = ? AND id <= ?))`;

function oldOrdinal(db: Database | UnwrappedDatabase, id: string): number {
    const row = db.prepare("SELECT time_created FROM message WHERE id = ?").get(id) as {
        time_created: number;
    };
    return (
        db.prepare(OLD_COUNT).get(SESSION, row.time_created, row.time_created, id) as {
            count: number;
        }
    ).count;
}

function insert(
    db: Database | UnwrappedDatabase,
    id: string,
    time: number,
    info: Record<string, unknown> = { role: "user" },
): void {
    db.prepare("INSERT INTO message VALUES (?, ?, ?, ?, ?)").run(
        id,
        SESSION,
        time,
        time,
        JSON.stringify(info),
    );
}

const id = (index: number) => `msg_${String(index).padStart(6, "0")}`;

/** A file store with `length` messages, a finished summary every 50th. */
function withStore(length: number, run: (path: string, reader: Database) => Promise<void> | void) {
    return async () => {
        const { dir, cleanup } = createTestTempDir("mc-ordinal-warmup-");
        const path = join(dir, "opencode-fixture.db");
        const setup = new UnwrappedDatabase(path);
        setup.exec("PRAGMA journal_mode = WAL");
        setup.exec(OPENCODE1_MESSAGE_PART_SCHEMA);
        setup.transaction(() => {
            for (let index = 0; index < length; index += 1)
                insert(
                    setup,
                    id(index),
                    index,
                    index % 50 === 49
                        ? { role: "assistant", summary: true, finish: "stop" }
                        : { role: "user" },
                );
        })();
        setup.close();
        const reader = new Database(path, { readonly: true });
        try {
            await run(path, reader);
        } finally {
            reader.close();
            cleanup();
        }
    };
}

afterEach(() => resetRawSessionOrdinalWarmupsForTest());

describe("canonical ordinal warm-up", () => {
    it("a canceled worker generation never opens its database after imports", async () => {
        const { dir, cleanup } = createTestTempDir("mc-canceled-warmup-");
        const path = join(dir, "must-not-be-created.db");
        const cancellation = new Int32Array(new SharedArrayBuffer(Int32Array.BYTES_PER_ELEMENT));
        Atomics.store(cancellation, 0, 1);
        const worker = new Worker(new URL("./raw-ordinal-warmup-worker.ts", import.meta.url), {
            workerData: {
                path,
                sessionId: SESSION,
                ftsRowidBackfill: true,
                openCancellation: cancellation.buffer,
            },
        });
        try {
            const reply = await new Promise<RawOrdinalWarmupReply>((resolve, reject) => {
                worker.on("message", (reply: RawOrdinalWarmupReply) => {
                    if (reply.kind !== "accepted") resolve(reply);
                });
                worker.on("error", reject);
                worker.on("exit", (code) =>
                    reject(new Error(`worker exited without reply: ${code}`)),
                );
            });
            expect(existsSync(path)).toBe(false);
            expect(reply.kind).toBe("error");
            if (reply.kind === "error")
                expect(reply.error).toContain("owner closed before database open");
        } finally {
            await worker.terminate();
            cleanup();
        }
    });

    it("does not start a warmup for an already closed owner", async () => {
        const controller = new AbortController();
        controller.abort();
        expect(
            await runSessionWarmupWorker(
                { path: ":memory:", sessionId: SESSION },
                { signal: controller.signal },
            ),
        ).toEqual({ failure: "stopped", detail: "stopped" });
    });

    it(
        "joins a terminated warmup when its owner closes",
        withStore(600, async (path) => {
            const controller = new AbortController();
            const running = runSessionWarmupWorker(
                { path, sessionId: SESSION },
                { signal: controller.signal },
            );
            controller.abort();
            expect(await running).toEqual({ failure: "stopped", detail: "stopped" });
        }),
    );

    it(
        "a stopped warm-up closes its connections and exits instead of being terminated",
        withStore(600, async (path) => {
            const before = getWorkerShutdownStats().get("raw-ordinal-warmup") ?? {
                graceful: 0,
                forced: 0,
            };
            const controller = new AbortController();
            const running = runSessionWarmupWorker(
                { path, sessionId: SESSION },
                { signal: controller.signal },
            );
            controller.abort();
            expect(await running).toEqual({ failure: "stopped", detail: "stopped" });
            expect(getWorkerShutdownStats().get("raw-ordinal-warmup")).toEqual({
                graceful: before.graceful + 1,
                forced: before.forced,
            });
        }),
    );

    it(
        "scans on a worker and leaves the serving connection nothing to scan",
        withStore(600, async (_path, reader) => {
            expect(isRawSessionSummaryWarm(reader, SESSION)).toBe(false);
            resetRawSessionOrdinalJsonRowsReadForTest();
            expect(
                await prewarmRawSessionOrdinalsForDb(reader, SESSION, { inThreadMaxRows: 10 }),
            ).toBe("warm");
            expect(isRawSessionSummaryWarm(reader, SESSION)).toBe(true);
            expect(readRawSessionMessageByIdFromDb(reader, SESSION, id(598))?.ordinal).toBe(
                oldOrdinal(reader, id(598)),
            );
            // Neither the warm-up nor the count scanned the session on this thread.
            expect(getRawSessionSummaryFullScansForTest()).toBe(0);
        }),
    );

    it(
        "counts rows written while the scan ran, including a reused top rowid and a summary behind the tail",
        withStore(300, async (path, reader) => {
            const epoch = getRawSessionSummaryEpoch(SESSION);
            // The worker's part: a scan on its own connection.
            const scanner = new Database(path, { readonly: true });
            const scan = scanRawSessionSummaryRows(scanner, SESSION);
            scanner.close();
            // Writes that land after the scan's snapshot and before it is installed.
            const writer = new UnwrappedDatabase(path);
            writer.exec("PRAGMA busy_timeout = 1000");
            writer.prepare("DELETE FROM message WHERE id = ?").run(id(299));
            insert(writer, "summary-late", 10, {
                role: "assistant",
                summary: true,
                finish: "stop",
            });
            insert(writer, "open-summary", 20, { role: "assistant", summary: true });
            insert(writer, "tail", 400);
            writer
                .prepare("UPDATE message SET data = ? WHERE id = 'open-summary'")
                .run(JSON.stringify({ role: "assistant", summary: true, finish: "stop" }));
            writer.close();
            expect(installRawSessionSummaryScan(reader, SESSION, scan, epoch)).toBe(false);
            expect(await prewarmRawSessionOrdinalsForDb(reader, SESSION)).toBe("warm");
            resetRawSessionOrdinalJsonRowsReadForTest();
            expect(readRawSessionMessageByIdFromDb(reader, SESSION, "tail")?.ordinal).toBe(
                oldOrdinal(reader, "tail"),
            );
            expect(readRawSessionMessageByIdFromDb(reader, SESSION, id(150))?.ordinal).toBe(
                oldOrdinal(reader, id(150)),
            );
            expect(getRawSessionSummaryFullScansForTest()).toBe(0);
        }),
    );

    it(
        "reports a failed worker, counts it, and does not start another for the session within the backoff",
        withStore(100, async (_path, reader) => {
            const missing = new URL("./no-such-raw-ordinal-worker.ts", import.meta.url);
            expect(
                await prewarmRawSessionOrdinalsForDb(reader, SESSION, {
                    entry: missing,
                    inThreadMaxRows: 10,
                }),
            ).toBe("failed");
            const failures = [...getRawOrdinalWarmupFailures().values()].reduce((a, b) => a + b, 0);
            expect(failures).toBe(1);
            // Within the backoff the answer is immediate and no worker starts.
            expect(
                await prewarmRawSessionOrdinalsForDb(reader, SESSION, {
                    entry: missing,
                    inThreadMaxRows: 10,
                }),
            ).toBe("failed");
            expect([...getRawOrdinalWarmupFailures().values()].reduce((a, b) => a + b, 0)).toBe(1);
            // The failure never scanned the session on this thread.
            expect(isRawSessionSummaryWarm(reader, SESSION)).toBe(false);
        }),
    );

    it(
        "stops a running worker on shutdown",
        withStore(100, async (_path, reader) => {
            const silent = new URL(
                "./raw-ordinal-warmup-silent-worker.fixture.ts",
                import.meta.url,
            );
            jest.useFakeTimers({ doNotFake: ["setImmediate"] });
            const resultMs = 60_000;
            const accepted = Promise.withResolvers<void>();
            const schedule = globalThis.setTimeout;
            const timers = spyOn(globalThis, "setTimeout").mockImplementation(((
                ...args: Parameters<typeof setTimeout>
            ) => {
                // The manager arms the result timer only after receiving the worker's reply.
                if (args[1] === resultMs) accepted.resolve();
                return schedule(...args);
            }) as typeof setTimeout);
            try {
                const pending = prewarmRawSessionOrdinalsForDb(reader, SESSION, {
                    entry: silent,
                    inThreadMaxRows: 10,
                    resultMs,
                });
                await accepted.promise;
                stopRawSessionOrdinalWarmups();
                // This worker ignores the shutdown message; drive forced termination.
                jest.advanceTimersByTime(2_000);
                expect(await pending).toBe("failed");
                expect(getRawOrdinalWarmupFailures().get("stopped")).toBe(1);
            } finally {
                timers.mockRestore();
                jest.useRealTimers();
            }
        }),
    );

    it(
        "scans even a small file session on the worker",
        withStore(100, async (_path, reader) => {
            expect(await prewarmRawSessionOrdinalsForDb(reader, SESSION)).toBe("warm");
            expect(isRawSessionSummaryWarm(reader, SESSION)).toBe(true);
            expect(countRawSessionMessageOrdinalsFromDb(reader, SESSION)).toBe(98);
        }),
    );
});

describe("message indexing waits for the warm-up", () => {
    it("does not read the session while its source cannot be prepared", async () => {
        const db = new Database(":memory:");
        let reads = 0;
        let prepares = 0;
        const source = Object.assign(
            (_sessionId: string, _messageId: string): RawMessage | null => {
                reads += 1;
                return null;
            },
            {
                prepare: async () => {
                    prepares += 1;
                    return false;
                },
            },
        );
        jest.useFakeTimers({ doNotFake: ["setImmediate"] });
        try {
            scheduleIncrementalIndex(db, "ses-deferred", "msg-1", source);
            jest.advanceTimersByTime(100);
            // Flush the prepare promise's continuations; retry time does not advance.
            await new Promise<void>((resolve) => setImmediate(resolve));
            expect({ prepares, reads }).toEqual({ prepares: 1, reads: 0 });
        } finally {
            __resetMessageIndexAsyncForTests();
            jest.useRealTimers();
            db.close();
        }
    });
});
