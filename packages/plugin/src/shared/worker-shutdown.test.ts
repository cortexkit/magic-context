import { Database } from "bun:sqlite";
import { afterEach, beforeEach, expect, jest, spyOn, test } from "bun:test";
import { EventEmitter } from "node:events";
import { join } from "node:path";
import { Worker } from "node:worker_threads";
import { createTestTempDir } from "./test-temp-dir";
import {
    createWorkerShutdown,
    exitOnWorkerClose,
    getWorkerShutdownStats,
    type WorkerClosePort,
} from "./worker-shutdown";

const cleanups: (() => void)[] = [];
// Only the parent's fallback timer is controlled; the worker still sends
// readiness and exits through its real message port on its own thread.
beforeEach(() => jest.useFakeTimers({ doNotFake: ["setImmediate"] }));
afterEach(() => {
    jest.useRealTimers();
    for (const cleanup of cleanups.splice(0)) cleanup();
});

async function start(mode: "cooperative" | "deaf" | "finish") {
    const { dir, cleanup } = createTestTempDir("mc-worker-shutdown-");
    cleanups.push(cleanup);
    const path = join(dir, "store.db");
    const owner = new Database(path);
    owner.exec("PRAGMA journal_mode=WAL");
    cleanups.unshift(() => owner.close());
    const worker = new Worker(new URL("./worker-shutdown.fixture.ts", import.meta.url), {
        workerData: { path, mode },
    });
    const exitCode = new Promise<number>((resolve) => worker.once("exit", resolve));
    await new Promise<void>((resolve) => worker.once("message", () => resolve()));
    return { owner, worker, exitCode };
}

function counts(site: string) {
    return { ...(getWorkerShutdownStats().get(site) ?? { graceful: 0, forced: 0 }) };
}

test("a worker asked to close shuts its connection and exits by itself", async () => {
    const site = "test-cooperative";
    const { owner, worker, exitCode } = await start("cooperative");
    const before = counts(site);
    const shutdown = createWorkerShutdown(worker, site, 10_000);
    await shutdown.close();
    expect(await exitCode).toBe(0);
    expect(counts(site)).toEqual({ graceful: before.graceful + 1, forced: before.forced });
    owner.exec("PRAGMA busy_timeout=0");
    owner.exec("BEGIN IMMEDIATE");
    owner.exec("ROLLBACK");
});

test("a worker that does not exit is terminated at the deadline", async () => {
    const site = "test-deaf";
    const { worker, exitCode } = await start("deaf");
    const before = counts(site);
    const shutdown = createWorkerShutdown(worker, site, 100);
    const terminate = spyOn(worker, "terminate");
    try {
        const closed = shutdown.close();
        jest.advanceTimersByTime(99);
        expect(terminate).not.toHaveBeenCalled();
        expect(counts(site)).toEqual(before);
        jest.advanceTimersByTime(1);
        expect(terminate).toHaveBeenCalledTimes(1);
        await closed;
        await exitCode;
        expect(counts(site)).toEqual({ graceful: before.graceful, forced: before.forced + 1 });
    } finally {
        // A bad fallback might not have sent terminate at all.
        if (terminate.mock.calls.length === 0) void worker.terminate();
        await exitCode;
        terminate.mockRestore();
    }
});

test("closing twice shares one shutdown, and closing an exited worker is a no-op", async () => {
    const site = "test-repeat";
    const { worker, exitCode } = await start("cooperative");
    const before = counts(site);
    const shutdown = createWorkerShutdown(worker, site, 10_000);
    const first = shutdown.close();
    expect(shutdown.close()).toBe(first);
    await first;
    await exitCode;
    expect(counts(site)).toEqual({ graceful: before.graceful + 1, forced: before.forced });

    const exited = await start("deaf");
    const late = createWorkerShutdown(exited.worker, site, 10_000);
    await exited.worker.terminate();
    await exited.exitCode;
    await late.close();
    expect(counts(site)).toEqual({ graceful: before.graceful + 1, forced: before.forced });
});

/** A port that records how many message listeners were attached when it closed. */
function recordingPort() {
    const events = new EventEmitter();
    const closedWith: number[] = [];
    const port = {
        on: (event: string, listener: (...args: unknown[]) => void) => {
            events.on(event, listener);
            return port;
        },
        off: (event: string, listener: (...args: unknown[]) => void) => {
            events.off(event, listener);
            return port;
        },
        close: () => {
            closedWith.push(events.listenerCount("message"));
        },
    };
    return { port: port as unknown as WorkerClosePort, events, closedWith };
}

test("closePort removes the close listener before the port closes", () => {
    const { port, events, closedWith } = recordingPort();
    const { closePort } = exitOnWorkerClose(port, () => {});
    expect(events.listenerCount("message")).toBe(1);
    closePort();
    // Closing again does not close the port twice.
    closePort();
    jest.runOnlyPendingTimers();
    // Bun 1.3.14 never ends a worker whose port closes with a listener attached.
    expect(closedWith).toEqual([0]);
});

test("a worker that closes its own port through closePort exits by itself", async () => {
    const { exitCode } = await start("finish");
    expect(await exitCode).toBe(0);
});
