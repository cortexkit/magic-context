import { describe, expect, jest, spyOn, test } from "bun:test";
import { ChildProcess } from "node:child_process";
import { Worker } from "node:worker_threads";
import { EmbeddingWorkerClient } from "./embedding-worker-client";
import { hostTurn, observeEmbeddingOwners, track } from "./embedding-worker-observer.fixture";

const entry = new URL("./embedding-worker.fixture.ts", import.meta.url);

type HarnessOptions = {
    stopGraceMs?: number;
    forcedExitWaitMs?: number;
    idleMs?: number;
    /** Worker data for the fixture. */
    data?: Record<string, unknown>;
    /**
     * Simulate a forced stop that does not end the worker: "terminate" ignores
     * `terminate()` and the default kill signal, "all" also ignores SIGKILL.
     */
    ignoreForce?: "terminate" | "all";
};

function harness(transport: "thread" | "child", options: HarnessOptions = {}) {
    const lines: string[] = [];
    const signals: (NodeJS.Signals | number | undefined)[] = [];
    jest.useFakeTimers({ doNotFake: ["setImmediate"] });
    const owners = observeEmbeddingOwners();
    // Count forced stops while keeping the real behaviour unless told otherwise.
    const originalTerminate = Worker.prototype.terminate;
    const originalKill = ChildProcess.prototype.kill;
    const terminate = spyOn(Worker.prototype, "terminate").mockImplementation(function (
        this: Worker,
    ) {
        if (options.ignoreForce) return new Promise<number>(() => {});
        return originalTerminate.call(this);
    });
    const kill = spyOn(ChildProcess.prototype, "kill").mockImplementation(function (
        this: ChildProcess,
        signal?: NodeJS.Signals | number,
    ) {
        signals.push(signal);
        if (options.ignoreForce === "all") return true;
        if (options.ignoreForce === "terminate" && signal !== "SIGKILL") return true;
        return originalKill.call(this, signal);
    });
    const client = new EmbeddingWorkerClient(
        options.data ?? {},
        entry,
        undefined,
        async () => transport === "thread",
        options.idleMs,
        {
            stopGraceMs: options.stopGraceMs,
            forcedExitWaitMs: options.forcedExitWaitMs,
            log: (line) => lines.push(line),
        },
    );
    return {
        client,
        lines,
        signals,
        owner: owners.owner,
        refOps: owners.refOps,
        /** How often the worker was stopped by force rather than asked. */
        forced: () => terminate.mock.calls.length + kill.mock.calls.length,
        async cleanup() {
            terminate.mockRestore();
            kill.mockRestore();
            try {
                await owners.cleanup();
                await client.dispose();
            } finally {
                jest.useRealTimers();
            }
        },
    };
}

/** Records how a request settled without awaiting it. */
function outcome(request: Promise<unknown>): Promise<string> {
    return request.then(
        () => "resolved",
        (error) => String(error),
    );
}

describe("embedding worker stop", () => {
    for (const transport of ["thread", "child"] as const) {
        test(`${transport}: a stop during an inference waits for it and never forces the worker`, async () => {
            const { client, lines, forced, owner, cleanup } = harness(transport);
            try {
                await client.request();
                const worker = owner();
                const inflight = outcome(client.request(["hold-inference"]));
                await worker.waitFor("inference-entered");
                const stop = track(client.dispose());
                expect(await worker.waitFor("stopping")).toMatchObject({ busy: true });
                await hostTurn();
                expect(stop.settled()).toBe(false);
                worker.release("finish-inference");
                await stop.promise;
                expect(await inflight).toBe("Error: embedding worker disposed");
                expect(forced()).toBe(0);
                expect(lines).toEqual([
                    expect.stringMatching(
                        /^\[magic-context\] embedding worker stopped \(embedding worker disposed; pid \d+[^;]*; inference running: yes \(for \d+ms\); stop took \d+ms\)$/,
                    ),
                ]);
            } finally {
                await cleanup();
            }
        });

        test(`${transport}: a stop with no inference running ends at once`, async () => {
            const { client, lines, forced, owner, cleanup } = harness(transport);
            try {
                await client.request(["hello"]);
                const stop = track(client.dispose());
                await owner().exit;
                await hostTurn();
                // A clean exit completes disposal without advancing the grace timer.
                expect(stop.settled()).toBe(true);
                await stop.promise;
                expect(forced()).toBe(0);
                expect(lines).toEqual([
                    expect.stringContaining("(embedding worker disposed; pid "),
                ]);
                expect(lines[0]).toContain("; inference running: no; stop took ");
            } finally {
                await cleanup();
            }
        });

        test(`${transport}: a worker that does not stop within the bound is forced and the log says so`, async () => {
            const { client, lines, forced, owner, cleanup } = harness(transport, {
                stopGraceMs: 150,
            });
            try {
                await client.request();
                const worker = owner();
                const hung = outcome(client.request(["hang"]));
                await worker.waitFor("hang");
                const stop = client.dispose();
                expect(await worker.waitFor("stopping")).toMatchObject({ busy: true });
                jest.advanceTimersByTime(149);
                await hostTurn();
                expect(forced()).toBe(0);
                jest.advanceTimersByTime(1);
                await hostTurn();
                expect(forced()).toBe(1);
                await stop;
                expect(await hung).toBe("Error: embedding worker disposed");
                expect(lines).toEqual([
                    expect.stringMatching(
                        /^\[magic-context\] embedding worker did not stop within 150ms; terminating it \(embedding worker disposed; pid \d+[^;]*; inference running: yes \(for \d+ms\)\)$/,
                    ),
                ]);
            } finally {
                await cleanup();
            }
        });
    }

    test("a worker still inside one call when the bound expires is reported as not answering", async () => {
        const blockedCall = new Int32Array(new SharedArrayBuffer(4));
        const { client, lines, forced, owner, cleanup } = harness("thread", {
            stopGraceMs: 100,
            data: { blockedCall },
        });
        try {
            await client.request();
            const inflight = outcome(client.request(["block-inference"]));
            await owner().waitFor("inference-entered");
            const stop = client.dispose();
            await hostTurn(); // Dispose has sent stop, but the worker cannot read it.
            jest.advanceTimersByTime(100);
            await hostTurn();
            expect(forced()).toBe(1);
            // Release the native-call stand-in after the force decision, so the
            // test does not rely on interrupting an Atomics.wait to reap it.
            Atomics.store(blockedCall, 0, 1);
            Atomics.notify(blockedCall, 0);
            await stop;
            expect(await inflight).toBe("Error: embedding worker disposed");
            expect(lines).toEqual([
                expect.stringMatching(
                    /did not stop within 100ms; terminating it \(.*inference running: yes \(for \d+ms\), no answer to the stop request\)$/,
                ),
            ]);
        } finally {
            Atomics.store(blockedCall, 0, 1);
            Atomics.notify(blockedCall, 0);
            await cleanup();
        }
    });

    test("a cancelled caller's inference still counts as running", async () => {
        const { client, lines, forced, owner, cleanup } = harness("thread");
        try {
            await client.request();
            const controller = new AbortController();
            const worker = owner();
            const request = outcome(client.request(["hold-inference"], controller.signal));
            await worker.waitFor("inference-entered");
            controller.abort();
            expect(await request).toBe("Error: embedding request aborted");
            // The caller has gone, but the worker is still inside its batch.
            const stop = track(client.dispose());
            expect(await worker.waitFor("stopping")).toMatchObject({ busy: true });
            await hostTurn();
            expect(stop.settled()).toBe(false);
            worker.release("finish-inference");
            await stop.promise;
            expect(forced()).toBe(0);
            expect(lines).toEqual([expect.stringContaining("; inference running: yes (for ")]);
        } finally {
            await cleanup();
        }
    });

    test("dispose also waits for a worker an earlier idle stop is still stopping", async () => {
        const { client, lines, forced, owner, cleanup } = harness("thread", { idleMs: 50 });
        try {
            await client.request();
            const controller = new AbortController();
            const worker = owner();
            const request = outcome(client.request(["hold-inference"], controller.signal));
            await worker.waitFor("inference-entered");
            // Once the last caller is gone, idle shutdown can start even though
            // the inference is still held by the fixture.
            controller.abort();
            expect(await request).toBe("Error: embedding request aborted");
            jest.advanceTimersByTime(50);
            expect(await worker.waitFor("stopping")).toMatchObject({ busy: true });
            const stop = track(client.dispose());
            await hostTurn();
            expect(stop.settled()).toBe(false);
            worker.release("finish-inference");
            await stop.promise;
            expect(forced()).toBe(0);
            expect(lines).toEqual([
                expect.stringMatching(
                    /^\[magic-context\] embedding worker stopped \(embedding worker idle; pid \d+; inference running: yes/,
                ),
            ]);
        } finally {
            await cleanup();
        }
    });

    for (const transport of ["thread", "child"] as const) {
        test(`${transport}: the client waits for the worker's real exit, not its stopped message`, async () => {
            const { client, lines, forced, owner, cleanup } = harness(transport, {
                data: { holdExit: true },
            });
            try {
                await client.request();
                const worker = owner();
                const stop = track(client.dispose());
                await worker.waitFor("stopped");
                await hostTurn();
                expect(stop.settled()).toBe(false);
                worker.release("exit");
                await stop.promise;
                expect(worker.exited()).toBe(true);
                expect(forced()).toBe(0);
                expect(lines).toEqual([expect.stringContaining("inference running: no;")]);
            } finally {
                await cleanup();
            }
        });

        test.skipIf(transport === "child" && process.platform === "win32")(
            `${transport}: a forced stop that never produces an exit settles within the bound and releases the worker`,
            async () => {
                const { client, lines, signals, refOps, forced, owner, cleanup } = harness(
                    transport,
                    {
                        stopGraceMs: 100,
                        forcedExitWaitMs: 150,
                        ignoreForce: "all",
                    },
                );
                try {
                    await client.request();
                    const worker = owner();
                    const hung = outcome(client.request(["hang"]));
                    await worker.waitFor("hang");
                    const stop = track(client.dispose());
                    await worker.waitFor("stopping");
                    jest.advanceTimersByTime(100);
                    await hostTurn();
                    expect(forced()).toBe(1);
                    expect(stop.settled()).toBe(false);
                    jest.advanceTimersByTime(149);
                    await hostTurn();
                    expect(stop.settled()).toBe(false);
                    jest.advanceTimersByTime(1);
                    await hostTurn();
                    if (transport === "child") {
                        expect(signals).toEqual([undefined, "SIGKILL"]);
                        expect(stop.settled()).toBe(false);
                        jest.advanceTimersByTime(200);
                        await hostTurn();
                    }
                    expect(stop.settled()).toBe(true);
                    await stop.promise;
                    expect(await hung).toBe("Error: embedding worker disposed");
                    expect(lines).toEqual([
                        expect.stringContaining("did not stop within 100ms; terminating it"),
                        expect.stringMatching(
                            transport === "child"
                                ? /has not exited 150ms after it was terminated and sent SIGKILL; no longer waiting for it \(embedding worker disposed; pid \d+, worker pid \d+\)$/
                                : /has not exited 150ms after it was terminated; no longer waiting for it \(embedding worker disposed; pid \d+\)$/,
                        ),
                    ]);
                    // The host is no longer held by a worker that never ended.
                    expect(refOps.at(-1)).toBe("unref");
                } finally {
                    await cleanup();
                }
            },
        );
    }

    test.skipIf(process.platform === "win32")(
        "child: a child that survives the termination gets SIGKILL once and its exit is awaited",
        async () => {
            const { client, lines, signals, owner, cleanup } = harness("child", {
                stopGraceMs: 100,
                forcedExitWaitMs: 150,
                ignoreForce: "terminate",
            });
            try {
                await client.request();
                const worker = owner();
                const hung = outcome(client.request(["hang"]));
                await worker.waitFor("hang");
                const stoppedAfterExit = client.dispose().then(() => worker.exited());
                await worker.waitFor("stopping");
                jest.advanceTimersByTime(100);
                await hostTurn();
                expect(signals).toEqual([undefined]);
                jest.advanceTimersByTime(150);
                await hostTurn();
                expect(signals).toEqual([undefined, "SIGKILL"]);
                expect(await stoppedAfterExit).toBe(true);
                expect(await hung).toBe("Error: embedding worker disposed");
                expect(lines).toEqual([
                    expect.stringContaining("did not stop within 100ms; terminating it"),
                ]);
            } finally {
                await cleanup();
            }
        },
    );

    test("dispose joining an earlier idle stop of a worker that never exits is bounded too", async () => {
        const { client, lines, forced, owner, cleanup } = harness("thread", {
            idleMs: 30,
            stopGraceMs: 100,
            forcedExitWaitMs: 150,
            ignoreForce: "all",
        });
        try {
            await client.request();
            const worker = owner();
            const controller = new AbortController();
            const request = outcome(client.request(["hang"], controller.signal));
            await worker.waitFor("hang");
            controller.abort();
            expect(await request).toBe("Error: embedding request aborted");
            jest.advanceTimersByTime(30);
            await worker.waitFor("stopping");
            const stop = track(client.dispose());
            await hostTurn();
            expect(stop.settled()).toBe(false);
            jest.advanceTimersByTime(100);
            await hostTurn();
            expect(forced()).toBe(1);
            expect(stop.settled()).toBe(false);
            jest.advanceTimersByTime(150);
            await hostTurn();
            expect(stop.settled()).toBe(true);
            await stop.promise;
            expect(lines).toEqual([
                expect.stringContaining("(embedding worker idle; pid "),
                expect.stringContaining("no longer waiting for it (embedding worker idle; pid "),
            ]);
        } finally {
            await cleanup();
        }
    });
});
