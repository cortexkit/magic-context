import { describe, expect, jest, spyOn, test } from "bun:test";
import { spawnSync } from "node:child_process";
import { rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import path from "node:path";
import { createTestTempDirFromPath } from "../../../shared/test-temp-dir";

import { createSmartNoteCapabilities, type SmartNoteCapabilityApi } from "./capabilities";
import { runCompiledSmartNoteCheck } from "./sandbox-runner";
import { SMART_NOTE_CHECK_FLOOR_MS, SmartNoteNetworkError } from "./types";

const fakeCap: SmartNoteCapabilityApi = {
    readFile: async (path) => (path === "ready.txt" ? "ready" : null),
    gitHeadSha: async () => "abc123",
    gitTag: async () => "v1.2.3",
    gitLog: async () => [{ sha: "abc", subject: "initial", authorDate: "2026-01-01T00:00:00Z" }],
    httpGet: async () => ({ status: 200, body: "ok" }),
};

const realSetTimeout = setTimeout;
const realClearTimeout = clearTimeout;
const hostTurn = () => new Promise<void>((resolve) => setImmediate(resolve));

async function withinTestDeadline<T>(promise: Promise<T>): Promise<T> {
    let timer: ReturnType<typeof setTimeout> | undefined;
    try {
        return await Promise.race([
            promise,
            new Promise<never>((_, reject) => {
                timer = realSetTimeout(
                    () => reject(new Error("sandbox did not settle or release its lock")),
                    15_000,
                );
            }),
        ]);
    } finally {
        realClearTimeout(timer);
    }
}

async function withSandboxClock(run: () => Promise<void>) {
    const finished = Promise.withResolvers<void>();
    const bounded = withinTestDeadline(finished.promise);
    jest.useFakeTimers({ doNotFake: ["setImmediate"] });
    try {
        void run().then(finished.resolve, finished.reject);
        await bounded;
    } finally {
        jest.useRealTimers();
    }
}

describe("compiled smart-note QuickJS runner", () => {
    test("runs a check with injected capabilities", async () => {
        const result = await runCompiledSmartNoteCheck({
            compiledCheck: `function check(cap) { return { met: cap.readFile("ready.txt") === "ready" }; }`,
            capabilities: fakeCap,
        });
        expect(result).toEqual({ ok: true, result: { met: true } });
    });

    test("rejects malformed return values", async () => {
        const result = await runCompiledSmartNoteCheck({
            compiledCheck: `function check() { return { reason: "nope" }; }`,
            capabilities: fakeCap,
        });
        expect(result.ok).toBe(false);
    });

    test("interrupts infinite loops as execution failures", async () => {
        await withSandboxClock(async () => {
            let executing = false;
            const readTime = performance.now.bind(performance);
            const clock = spyOn(performance, "now").mockImplementation(() => {
                // The VM polls the clock from its interrupt handler. Move both
                // clocks there so the loop spends CPU budget without real delay.
                if (executing) jest.advanceTimersByTime(2_000);
                return readTime();
            });
            try {
                const result = await runCompiledSmartNoteCheck({
                    compiledCheck: `function check() { while (true) {} }`,
                    capabilities: fakeCap,
                    onExecutionStart: () => {
                        executing = true;
                    },
                    timeoutMs: 10_000,
                });
                expect(result).toMatchObject({
                    ok: false,
                    cancelled: false,
                    error: "smart-note check exceeded CPU budget",
                });
            } finally {
                clock.mockRestore();
            }
        });
    }, 30_000);

    test("returns a typed cancelled result for a pre-aborted run", async () => {
        const controller = new AbortController();
        controller.abort(new Error("sweep deadline"));

        const result = await runCompiledSmartNoteCheck({
            compiledCheck: `function check() { return { met: true }; }`,
            capabilities: fakeCap,
            signal: controller.signal,
        });

        expect(result).toEqual({
            ok: false,
            cancelled: true,
            error: "sweep deadline",
            network: false,
        });
    });

    test("aborts host capabilities on the run timeout and frees the shared lock", async () => {
        await withSandboxClock(async () => {
            const entered = Promise.withResolvers<void>();
            let sawAbort = false;
            const run = runCompiledSmartNoteCheck({
                compiledCheck: `function check(cap) { cap.httpGet("https://example.test/"); return { met: false }; }`,
                capabilityFactory: (signal) => ({
                    ...fakeCap,
                    httpGet: () =>
                        new Promise((_resolve, reject) => {
                            signal.addEventListener(
                                "abort",
                                () => {
                                    sawAbort = true;
                                    reject(
                                        new SmartNoteNetworkError("SMART_NOTE_NETWORK: aborted"),
                                    );
                                },
                                { once: true },
                            );
                            entered.resolve();
                        }),
                }),
                timeoutMs: 100,
            });
            await entered.promise;
            jest.advanceTimersByTime(99);
            expect(sawAbort).toBe(false);
            jest.advanceTimersByTime(1);
            expect(sawAbort).toBe(true);
            expect(await run).toMatchObject({ ok: false, cancelled: false, network: true });
            const followup = await runCompiledSmartNoteCheck({
                compiledCheck: `function check() { return { met: true }; }`,
                capabilities: fakeCap,
            });
            expect(followup).toEqual({ ok: true, result: { met: true } });
        });
    }, 30_000);

    test.each([
        "httpGet",
        "readFile",
        "gitHeadSha",
        "gitTag",
        "gitLog",
    ] as const)("settles by its deadline and releases the lock when %s ignores abort forever", async (method) => {
        await withSandboxClock(async () => {
            const entered = Promise.withResolvers<AbortSignal>();
            const owner = runCompiledSmartNoteCheck({
                compiledCheck: `function check(cap) { cap.${method}("https://api.github.com/never"); return {met:true}; }`,
                capabilityFactory: (signal) => {
                    return {
                        ...fakeCap,
                        [method]: () => {
                            entered.resolve(signal);
                            // Deliberately ignore the signal: the VM bridge, not
                            // a cooperative transport, must enforce the deadline.
                            return new Promise<never>(() => {});
                        },
                    };
                },
                timeoutMs: 100,
            });
            const runSignal = await entered.promise;
            // Queue while the owner holds the shared asyncify suspension stack.
            const followup = runCompiledSmartNoteCheck({
                compiledCheck:
                    'function check(cap) { return {met:cap.readFile("ready.txt") === "ready"}; }',
                capabilities: fakeCap,
            });
            jest.advanceTimersByTime(99);
            expect(runSignal.aborted).toBe(false);
            jest.advanceTimersByTime(1);
            expect(runSignal.aborted).toBe(true);
            const result = await owner;
            expect(result).toMatchObject({
                ok: false,
                cancelled: false,
                network: method === "httpGet",
                persistent: false,
            });
            if (result.ok || result.cancelled) throw new Error("expected deadline failure");
            if (method === "httpGet") {
                expect(result.error).toContain("timed out waiting on HTTP");
                expect(result.retryAt).toBe(Date.now() + SMART_NOTE_CHECK_FLOOR_MS);
            } else {
                expect(result.error).toContain("timed out");
                expect(result.retryAt).toBeUndefined();
            }
            expect(await followup).toEqual({ ok: true, result: { met: true } });
        });
    }, 30_000);

    test.each([
        "resolve",
        "reject",
    ] as const)("a capability's late %s cannot resume a disposed VM or corrupt the next check", async (settlement) => {
        await withSandboxClock(async () => {
            const entered = Promise.withResolvers<() => void>();
            let result: Awaited<ReturnType<typeof runCompiledSmartNoteCheck>> | undefined;
            const run = runCompiledSmartNoteCheck({
                compiledCheck:
                    'function check(cap) { cap.httpGet("https://example.test/"); return {met:true}; }',
                capabilities: {
                    ...fakeCap,
                    httpGet: () =>
                        new Promise((resolve, reject) => {
                            entered.resolve(() =>
                                settlement === "resolve"
                                    ? resolve({ status: 200, body: "late" })
                                    : reject(new Error("late transport error")),
                            );
                        }),
                },
                timeoutMs: 75,
            });
            void run.then((value) => {
                result = value;
            });
            const settle = await entered.promise;
            try {
                jest.advanceTimersByTime(75);
                await hostTurn();
                expect(result).toMatchObject({ ok: false, cancelled: false, network: true });
                const followup = runCompiledSmartNoteCheck({
                    compiledCheck:
                        'function check(cap) { return {met:cap.readFile("ready.txt") === "ready"}; }',
                    capabilities: {
                        ...fakeCap,
                        readFile: async () => {
                            // Resolve/reject the old transport while a different VM
                            // is using the same module's asyncify stack.
                            settle();
                            await hostTurn();
                            return "ready";
                        },
                    },
                });
                expect(await followup).toEqual({ ok: true, result: { met: true } });
            } finally {
                settle();
                await run;
            }
        });
    }, 30_000);

    test("rejects a project FIFO without wedging the shared sandbox lock", async () => {
        const dir = await createTestTempDirFromPath(path.join(tmpdir(), "mc-smart-note-fifo-"));
        jest.useFakeTimers({ doNotFake: ["setImmediate"] });
        try {
            const fifo = path.join(dir, "events.fifo");
            const created = spawnSync("mkfifo", [fifo], { windowsHide: true });
            if (created.error || created.status !== 0) return;

            const controller = new AbortController();
            const fifoRead = Promise.withResolvers<string | null>();
            const httpEntered = Promise.withResolvers<void>();
            const run = runCompiledSmartNoteCheck({
                compiledCheck: `function check(cap) { cap.readFile("events.fifo"); cap.httpGet("https://example.test/"); return { met: false }; }`,
                capabilityFactory: (signal) => {
                    const capabilities = createSmartNoteCapabilities({ projectRoot: dir, signal });
                    return {
                        ...capabilities,
                        readFile: async (name) => {
                            const value = await capabilities.readFile(name);
                            fifoRead.resolve(value);
                            return value;
                        },
                        httpGet: () =>
                            new Promise((_resolve, reject) => {
                                const abort = () =>
                                    reject(
                                        new SmartNoteNetworkError("SMART_NOTE_NETWORK: aborted"),
                                    );
                                if (signal.aborted) abort();
                                else signal.addEventListener("abort", abort, { once: true });
                                httpEntered.resolve();
                            }),
                    };
                },
                signal: controller.signal,
            });
            let result: Awaited<typeof run>;
            try {
                // Reaching HTTP proves the real file capability did not try to
                // read the FIFO as a regular file. Only then cancel this sweep.
                expect(await withinTestDeadline(fifoRead.promise)).toBeNull();
                await withinTestDeadline(httpEntered.promise);
                controller.abort(new Error("sweep budget exhausted"));
                result = await withinTestDeadline(run);
            } finally {
                controller.abort(new Error("test ended"));
            }
            expect(result.ok).toBe(false);
            if (!result.ok) expect(result.cancelled).toBe(true);

            const followup = await runCompiledSmartNoteCheck({
                compiledCheck: `function check() { return { met: true }; }`,
                capabilities: fakeCap,
            });
            expect(followup).toEqual({ ok: true, result: { met: true } });
        } finally {
            jest.useRealTimers();
            await rm(dir, { recursive: true, force: true });
        }
    }, 30_000);

    test("serializes concurrent checks whose host calls suspend (shared-module asyncify safety)", async () => {
        await withSandboxClock(async () => {
            // Regression for QuickJSUseAfterFree: the asyncify module has ONE
            // suspension stack; before serialization, two checks suspended in host
            // awaits at once corrupted it and resumed against a disposed context.
            // Hold the first capability until every contender has had a turn to
            // acquire the VM. Only the lock owner may enter the capability.
            const entered = Promise.withResolvers<void>();
            const release = Promise.withResolvers<void>();
            let calls = 0;
            const slowCap: SmartNoteCapabilityApi = {
                ...fakeCap,
                readFile: async (path) => {
                    calls++;
                    entered.resolve();
                    await release.promise;
                    return path === "ready.txt" ? "ready" : null;
                },
            };
            const check = `function check(cap) { return { met: cap.readFile("ready.txt") === "ready" }; }`;
            const results = Promise.all(
                Array.from({ length: 8 }, () =>
                    runCompiledSmartNoteCheck({ compiledCheck: check, capabilities: slowCap }),
                ),
            );
            try {
                await withinTestDeadline(entered.promise);
                await hostTurn();
                expect(calls).toBe(1);
            } finally {
                release.resolve();
            }
            for (const result of await withinTestDeadline(results)) {
                expect(result).toEqual({ ok: true, result: { met: true } });
            }
        });
    }, 30_000);

    test("returns a queued run promptly when its sweep is cancelled", async () => {
        await withSandboxClock(async () => {
            const entered = Promise.withResolvers<void>();
            const releaseOwner = Promise.withResolvers<{ status: number; body: string }>();
            const owner = runCompiledSmartNoteCheck({
                compiledCheck: `function check(cap) { cap.httpGet("https://example.test/"); return { met: false }; }`,
                capabilityFactory: () => ({
                    ...fakeCap,
                    httpGet: () => {
                        entered.resolve();
                        return releaseOwner.promise;
                    },
                }),
            });
            try {
                await withinTestDeadline(entered.promise);
                const controller = new AbortController();
                let result: Awaited<typeof owner> | undefined;
                void runCompiledSmartNoteCheck({
                    compiledCheck: `function check() { return { met: true }; }`,
                    capabilities: fakeCap,
                    signal: controller.signal,
                }).then((value) => {
                    result = value;
                });
                // Drain the already-loaded module's continuations so the second
                // run is waiting for the lock, not for module acquisition.
                await hostTurn();
                expect(result).toBeUndefined();
                controller.abort(new Error("sweep deadline"));
                await hostTurn();
                expect(result).toEqual({
                    ok: false,
                    cancelled: true,
                    error: "sweep deadline",
                    network: false,
                });
            } finally {
                releaseOwner.resolve({ status: 200, body: "ok" });
                expect(await withinTestDeadline(owner)).toEqual({
                    ok: true,
                    result: { met: false },
                });
            }
        });
    }, 30_000);
});
