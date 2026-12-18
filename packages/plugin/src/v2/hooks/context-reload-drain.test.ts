import { expect, jest, spyOn, test } from "bun:test";
import { writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { type ContextDatabase, getOrCreateSessionMeta } from "../../features/magic-context/storage";
import * as rebase from "../../features/magic-context/store-generation-rebase";
import * as tokenizer from "../../hooks/magic-context/read-session-formatting";
import * as systemPrompt from "../../hooks/magic-context/system-prompt-hash";
import * as dreamTimer from "../../plugin/dream-timer";
import * as logger from "../../shared/logger";
import * as modelCache from "../../shared/models-dev-cache";
import * as notifications from "../../shared/rpc-notifications";
import * as legacyCleanup from "../hidden-child-cleanup";
import { HIDDEN_CHILD_SWEEP_INTERVAL_MS } from "../hidden-child-sweep";
import * as hiddenCompletion from "../hidden-completion";
import { V2StoreReader, V2StoreReaderPool } from "../store-reader";
import { type Oc2ContextFixture, oc2ContextFixture } from "./__tests__/oc2-context.fixture";
import { USAGE_EVENT_TYPES } from "./context";
import { HiddenChildHook } from "./hidden-child";
import { HEAD_IDS } from "./payload";
import { V2ContextRefusal } from "./refusal";
import * as storageGate from "./storage-gate";
import type { SessionContext } from "./types";

const reloadMessage =
    "Magic Context was reloading [MC-S06]. Your message is kept and is sent with your next message.";
const area = "context-reload-drain";
const off = { compaction: { enabled: false } };

function gate() {
    const entered = Promise.withResolvers<void>();
    const release = Promise.withResolvers<void>();
    return {
        entered: entered.promise,
        async pause() {
            entered.resolve();
            await release.promise;
        },
        release: () => release.resolve(),
    };
}

type Gate = ReturnType<typeof gate>;
type Window = "usage" | "rebase" | "system prompt" | "tokenizer" | "session lookup";

function pauseWindow(f: Oc2ContextFixture, window: Window, barrier: Gate) {
    switch (window) {
        case "rebase": {
            const original = rebase.rebaseSessionCoordinatesAsync;
            return spyOn(rebase, "rebaseSessionCoordinatesAsync").mockImplementationOnce(
                async (options) => {
                    await barrier.pause();
                    return original(options);
                },
            );
        }
        case "system prompt": {
            const original = systemPrompt.createSystemPromptHashHandler;
            return spyOn(systemPrompt, "createSystemPromptHashHandler").mockImplementationOnce(
                (options) => {
                    const result = original(options);
                    const handler = result.handler;
                    return {
                        ...result,
                        handler: async (...args) => {
                            await barrier.pause();
                            return handler(...args);
                        },
                    };
                },
            );
        }
        case "tokenizer": {
            const original = tokenizer.preloadTokenizer;
            return spyOn(tokenizer, "preloadTokenizer").mockImplementationOnce(async () => {
                await barrier.pause();
                return original();
            });
        }
        case "session lookup": {
            const original = f.hostSession.get;
            return spyOn(f.hostSession, "get").mockImplementationOnce(async (options) => {
                await barrier.pause();
                return original(options);
            });
        }
        case "usage":
            return undefined;
    }
}

async function atGate<T, U>(entered: Promise<U>, pending: Promise<T>): Promise<U> {
    return Promise.race([
        entered,
        pending.then(() => {
            throw new Error("The hook settled before reaching the gate");
        }),
    ]);
}

function watchPoolDrain() {
    const started = Promise.withResolvers<V2StoreReaderPool>();
    const original = V2StoreReaderPool.prototype.closeWhenIdle;
    const spy = spyOn(V2StoreReaderPool.prototype, "closeWhenIdle").mockImplementation(function (
        this: V2StoreReaderPool,
        timeoutMs,
    ) {
        const pending = original.call(this, timeoutMs);
        started.resolve(this);
        return pending;
    });
    return { started: started.promise, restore: () => spy.mockRestore() };
}

function expectReload(error: unknown) {
    expect(error).toBeInstanceOf(V2ContextRefusal);
    expect(error).toHaveProperty("message", reloadMessage);
}

function spyOnNextStep(f: Oc2ContextFixture, window: Window) {
    switch (window) {
        case "usage":
            return spyOn(rebase, "rebaseSessionCoordinatesAsync");
        case "rebase":
            return spyOn(systemPrompt, "createSystemPromptHashHandler");
        case "system prompt":
            return spyOn(tokenizer, "preloadTokenizer");
        case "tokenizer":
            return spyOn(f.hostSession, "get");
        case "session lookup":
            return spyOn(V2StoreReaderPool.prototype, "open");
    }
}

async function pausedContext(window: Window, expire = false, compactionOff = false) {
    const barrier = gate();
    let pauseUsage = false;
    const f = await oc2ContextFixture(1071, {
        area,
        configOverrides: compactionOff ? off : {},
        listModels: async () => {
            if (pauseUsage) await barrier.pause();
            return [];
        },
    });
    if (compactionOff)
        writeFileSync(join(dirname(process.env.HOME!), "ARCHITECTURE.md"), "Reload test notes.");
    const seam = pauseWindow(f, window, barrier);
    const drain = watchPoolDrain();
    const interrupt = spyOn(f.hostSession, "interrupt");
    const notice = spyOn(notifications, "pushNotification");
    jest.useFakeTimers({ doNotFake: ["Date", "setImmediate"] });
    pauseUsage = window === "usage";
    let passReturned = false;
    const pass = f.attempt().then((turn) => {
        passReturned = true;
        return turn;
    });
    let disposed = false;
    let shutdown: Promise<void> | undefined;
    let nextStep: ReturnType<typeof spyOnNextStep> | undefined;
    try {
        await atGate(barrier.entered, pass);
        shutdown = f.disposeHook().then(() => {
            disposed = true;
        });
        const pool = await atGate(drain.started, shutdown);
        if (expire) {
            jest.advanceTimersByTime(999);
            await new Promise<void>((resolve) => setImmediate(resolve));
            expect(disposed).toBe(false);
            jest.advanceTimersByTime(1);
            await new Promise<void>((resolve) => setImmediate(resolve));
            expect(disposed).toBe(true);
            expect(passReturned).toBe(false);
        }
        if (expire && !compactionOff) nextStep = spyOnNextStep(f, window);
        barrier.release();
        const turn = await pass;
        expect(pool.isClosed()).toBe(true);
        if (expire && !compactionOff) {
            expect(nextStep).not.toHaveBeenCalled();
            expectReload(turn.error);
            expect(interrupt).toHaveBeenCalledWith({ sessionID: f.session });
            expect(notice).toHaveBeenCalledWith(
                "toast",
                { message: reloadMessage, variant: "error" },
                f.session,
            );
            expect(turn.logs.some((line) => line.includes(reloadMessage))).toBe(true);
        } else {
            expect(turn.error).toBeUndefined();
            expect(interrupt).not.toHaveBeenCalled();
            expect(turn.draft.messages.some((message) => message.id === HEAD_IDS[0])).toBe(true);
            for (const row of [f.rows[0]!, f.rows.at(-1)!])
                expect(JSON.stringify(turn.draft.messages)).toContain(row.text.trim());
        }
    } finally {
        barrier.release();
        await pass;
        jest.advanceTimersByTime(1000);
        await shutdown;
        jest.useRealTimers();
        notice.mockRestore();
        nextStep?.mockRestore();
        interrupt.mockRestore();
        drain.restore();
        seam?.mockRestore();
        await f.cleanup();
    }
}

for (const window of ["usage", "rebase", "system prompt", "tokenizer", "session lookup"] as const) {
    test(`context serves history during reload at ${window}`, () => pausedContext(window));
    test(`expired context stops before the next step after ${window}`, () =>
        pausedContext(window, true));
}

test("compaction off can finish during reload", () => pausedContext("rebase", false, true));

test("compaction off still serves after the pool drain expires", () =>
    pausedContext("rebase", true, true));

test("compaction off transforms a late pass while the pool is open and skips when closed", async () => {
    const f = await oc2ContextFixture(1082, { area, configOverrides: off });
    writeFileSync(join(dirname(process.env.HOME!), "ARCHITECTURE.md"), "Reload test notes.");
    const barrier = gate();
    const original = V2StoreReaderPool.prototype.closeWhenIdle;
    const drain = spyOn(V2StoreReaderPool.prototype, "closeWhenIdle").mockImplementationOnce(
        async function (this: V2StoreReaderPool, timeoutMs) {
            await barrier.pause();
            return original.call(this, timeoutMs);
        },
    );
    const interrupt = spyOn(f.hostSession, "interrupt");
    const shutdown = f.disposeHook();
    try {
        await atGate(barrier.entered, shutdown);
        const open = await f.attempt();
        expect(open.error).toBeUndefined();
        expect(open.draft.messages.some((message) => message.id === HEAD_IDS[0])).toBe(true);
        barrier.release();
        await shutdown;
        const closed = await f.attempt();
        expect(closed.error).toBeUndefined();
        expect(closed.draft.messages.some((message) => message.id === HEAD_IDS[0])).toBe(false);
        expect(interrupt).not.toHaveBeenCalled();
    } finally {
        barrier.release();
        await shutdown;
        interrupt.mockRestore();
        drain.mockRestore();
        await f.cleanup();
    }
});

test("reload refusal keeps its wording when the host interrupt fails", async () => {
    const f = await oc2ContextFixture(1083, { area });
    const interrupt = spyOn(f.hostSession, "interrupt").mockRejectedValueOnce(
        new Error("Host interrupt failed"),
    );
    try {
        await f.disposeHook();
        const turn = await f.attempt();
        expect(interrupt).toHaveBeenCalledWith({ sessionID: f.session });
        expectReload(turn.error);
    } finally {
        interrupt.mockRestore();
        await f.cleanup();
    }
});

test("unrelated context refusal keeps its own reason", async () => {
    const f = await oc2ContextFixture(1084, { area });
    const preload = spyOn(tokenizer, "preloadTokenizer").mockRejectedValueOnce(
        new Error("Tokenizer preload failed"),
    );
    const interrupt = spyOn(f.hostSession, "interrupt");
    try {
        const turn = await f.attempt();
        expect(turn.error).toHaveProperty(
            "message",
            "Magic Context refused to send an unsafe prompt.",
        );
        expect(interrupt).toHaveBeenCalledTimes(1);
    } finally {
        interrupt.mockRestore();
        preload.mockRestore();
        await f.cleanup();
    }
});

test("context started during disposal refuses before opening a reader", async () => {
    const f = await oc2ContextFixture(1072, { area });
    const barrier = gate();
    const original = V2StoreReaderPool.prototype.closeWhenIdle;
    const drain = spyOn(V2StoreReaderPool.prototype, "closeWhenIdle").mockImplementation(
        async function (this: V2StoreReaderPool, timeoutMs) {
            await barrier.pause();
            return original.call(this, timeoutMs);
        },
    );
    const open = spyOn(V2StoreReaderPool.prototype, "open");
    const shutdown = f.disposeHook();
    try {
        await atGate(barrier.entered, shutdown);
        const turn = await f.attempt();
        expect(open).not.toHaveBeenCalled();
        expectReload(turn.error);
    } finally {
        barrier.release();
        await shutdown;
        open.mockRestore();
        drain.mockRestore();
        await f.cleanup();
    }
});

test("a refused pool hold uses the same reload refusal before opening a reader", async () => {
    const f = await oc2ContextFixture(1073, { area });
    const original = V2StoreReaderPool.prototype.open;
    let pool: V2StoreReaderPool | undefined;
    const open = spyOn(V2StoreReaderPool.prototype, "open").mockImplementation(function (
        this: V2StoreReaderPool,
        path,
    ) {
        pool = this;
        return original.call(this, path);
    });
    let release: (() => void) | undefined;
    const notice = spyOn(notifications, "pushNotification");
    try {
        await f.pass();
        if (!pool) throw new Error("The first context pass did not open the pool");
        release = pool.hold();
        pool.close();
        expect(pool.isClosed()).toBe(false);
        open.mockClear();
        const turn = await f.attempt();
        expect(open).not.toHaveBeenCalled();
        expectReload(turn.error);
        expect(notice).toHaveBeenCalledWith(
            "toast",
            { message: reloadMessage, variant: "error" },
            f.session,
        );
        expect(turn.logs.some((line) => line.includes(reloadMessage))).toBe(true);
    } finally {
        release?.();
        notice.mockRestore();
        open.mockRestore();
        await f.cleanup();
    }
});

test("compaction after disposal refuses without opening a reader", async () => {
    const f = await oc2ContextFixture(1074, { area });
    const open = spyOn(V2StoreReaderPool.prototype, "open");
    const interrupt = spyOn(f.hostSession, "interrupt");
    try {
        await f.disposeHook();
        const error = await f.prepareCompaction().catch((cause: unknown) => cause);
        expect(open).not.toHaveBeenCalled();
        expect(interrupt).toHaveBeenCalledWith({ sessionID: f.session });
        expectReload(error);
    } finally {
        interrupt.mockRestore();
        open.mockRestore();
        await f.cleanup();
    }
});

function pauseStorageProbe(barrier: Gate, probeAlreadyReady = false) {
    const original = storageGate.createV2StorageGate;
    let armed = false;
    const storage = spyOn(storageGate, "createV2StorageGate").mockImplementationOnce((options) => {
        const real = original(options);
        return {
            ...real,
            probe: () => {
                if (!armed) return real.probe();
                if (probeAlreadyReady) return barrier.pause().then(() => real.current());
                return barrier.pause().then(() => real.probe());
            },
        };
    });
    return {
        arm: () => {
            armed = true;
        },
        restore: () => storage.mockRestore(),
    };
}

test.each([
    "timer",
    "context pass",
] as const)("storage recovery registers maintenance once when the %s starts the shared open", async (first) => {
    const f = await oc2ContextFixture(1089, { area, mockStorageBoot: false });
    await f.disposeHook();
    const opened = Promise.withResolvers<ContextDatabase | null>();
    const reopenStarted = Promise.withResolvers<void>();
    const bothProbed = Promise.withResolvers<void>();
    const registered = Promise.withResolvers<void>();
    let probes = 0;
    let opens = 0;
    let now = 0;
    const original = storageGate.createV2StorageGate;
    const gateSpy = spyOn(storageGate, "createV2StorageGate").mockImplementationOnce((options) => {
        const storage = original({
            ...options,
            now: () => now,
            open: () => {
                if (++opens === 1)
                    throw Object.assign(new Error("writer busy"), { code: "SQLITE_BUSY" });
                reopenStarted.resolve();
                return opened.promise;
            },
        });
        return {
            ...storage,
            probe: () => {
                const result = storage.probe();
                if (++probes === 3) bothProbed.resolve();
                return result;
            },
        };
    });
    const stopped = jest.fn();
    const registration = spyOn(dreamTimer, "startDreamScheduleTimer").mockImplementation(
        async () => {
            registered.resolve();
            return stopped;
        },
    );
    jest.useFakeTimers({ doNotFake: ["Date", "setImmediate"] });
    let pass: ReturnType<Oc2ContextFixture["pass"]> | undefined;
    try {
        await f.restart();
        now = 30_000;
        if (first === "context pass") {
            pass = f.pass();
            await atGate(reopenStarted.promise, pass);
            jest.advanceTimersByTime(30_000);
        } else {
            jest.advanceTimersByTime(30_000);
            await reopenStarted.promise;
            pass = f.pass();
        }
        await atGate(bothProbed.promise, pass);
        expect(opens).toBe(2);
        expect(registration).not.toHaveBeenCalled();
        opened.resolve(f.db);
        await pass;
        await registered.promise;
        expect(registration).toHaveBeenCalledTimes(1);
        expect(registration.mock.calls[0]?.[0].directory).toBe(dirname(process.env.OPENCODE_DB!));
        const stopping = f.disposeHook();
        jest.advanceTimersByTime(600_000);
        await stopping;
        expect(opens).toBe(2);
        expect(registration).toHaveBeenCalledTimes(1);
        expect(stopped).toHaveBeenCalledTimes(1);
    } finally {
        opened.resolve(null);
        await pass?.catch(() => {});
        jest.useRealTimers();
        gateSpy.mockRestore();
        registration.mockRestore();
        await f.cleanup();
    }
});

test.each([
    "model list",
    "model list rejects",
    "limit refresh",
] as const)("usage does not write when %s returns after give-up", async (window) => {
    const barrier = gate();
    const reply = Promise.withResolvers<string>();
    const workerDone = Promise.withResolvers<void>();
    let armed = false;
    const original = modelCache.refreshModelLimitsFromApi;
    const refresh = spyOn(modelCache, "refreshModelLimitsFromApi").mockImplementation(
        async (...args) => {
            if (armed && window === "limit refresh") await barrier.pause();
            return original(...args);
        },
    );
    const f = await oc2ContextFixture(1087, {
        area,
        limit: { context: 1_000_000 },
        async listModels() {
            if (armed && window !== "limit refresh") {
                await barrier.pause();
                if (window === "model list rejects") throw new Error("model catalog unavailable");
            }
            return [{ id: "gpt-4.1", providerID: "openai", limit: { context: 1_000_000 } }];
        },
        async *eventStream(options) {
            if (!("types" in options) || options.types !== USAGE_EVENT_TYPES) return;
            try {
                const sessionID = await reply.promise;
                yield { type: "model.updated" };
                yield { type: "session.execution.succeeded", data: { sessionID } };
            } finally {
                workerDone.resolve();
            }
        },
    });
    try {
        await f.pass();
        f.respond(1, 120_000);
        const tokens = () => getOrCreateSessionMeta(f.db, f.session).lastInputTokens;
        const before = tokens();
        refresh.mockClear();
        armed = true;
        reply.resolve(f.session);
        await barrier.entered;
        jest.useFakeTimers({ doNotFake: ["Date", "setImmediate"] });
        const disposal = f.disposeHook();
        try {
            jest.advanceTimersByTime(5000);
            await disposal;
        } finally {
            barrier.release();
        }
        await workerDone.promise;
        expect(tokens()).toBe(before);
        expect(refresh).toHaveBeenCalledTimes(window === "limit refresh" ? 1 : 0);
    } finally {
        barrier.release();
        reply.resolve(f.session);
        jest.useRealTimers();
        refresh.mockRestore();
        await f.cleanup();
    }
});

test("v2 usage finishing during disposal does not rearm the idle fold timer", async () => {
    const catalog = gate();
    const firstReply = Promise.withResolvers<string>();
    const firstHandled = Promise.withResolvers<void>();
    const secondReply = Promise.withResolvers<void>();
    const usageAborted = Promise.withResolvers<void>();
    let pauseCatalog = false;
    let f: Oc2ContextFixture | undefined;
    let disposal: Promise<void> | undefined;
    const schedule = spyOn(globalThis, "setTimeout");
    const cancel = spyOn(globalThis, "clearTimeout");
    const pendingIdleFolds = () =>
        schedule.mock.results.filter(({ value }, i) => {
            const delay = schedule.mock.calls[i]?.[1] ?? 0;
            // The replies just completed, so their 30-minute timers are still near full length.
            return (
                delay > 29 * 60_000 &&
                delay <= 30 * 60_000 + 1 &&
                !cancel.mock.calls.some(([timer]) => timer === value)
            );
        });
    try {
        f = await oc2ContextFixture(1089, {
            area,
            cacheTtl: "30m",
            async listModels() {
                if (pauseCatalog) await catalog.pause();
                return [{ id: "gpt-4.1", providerID: "openai", limit: { context: 1_000_000 } }];
            },
            async *eventStream(options) {
                if (!("types" in options) || options.types !== USAGE_EVENT_TYPES) return;
                options.signal.addEventListener("abort", () => usageAborted.resolve(), {
                    once: true,
                });
                const sessionID = await firstReply.promise;
                if (!sessionID || options.signal.aborted) return;
                const succeeded = { type: "session.execution.succeeded", data: { sessionID } };
                yield succeeded;
                firstHandled.resolve();
                await secondReply.promise;
                if (options.signal.aborted) return;
                yield { type: "model.updated" };
                yield succeeded;
            },
        });
        await f.pass();
        f.respond(1, 120_000);
        firstReply.resolve(f.session);
        await firstHandled.promise;
        expect(pendingIdleFolds()).toHaveLength(1);

        f.respond(1, 130_000);
        pauseCatalog = true;
        secondReply.resolve();
        await catalog.entered;
        jest.useFakeTimers({ doNotFake: ["Date", "setImmediate"] });
        disposal = f.disposeHook();
        await atGate(usageAborted.promise, disposal);
        expect(pendingIdleFolds()).toHaveLength(0);

        catalog.release();
        await disposal;
        expect(getOrCreateSessionMeta(f.db, f.session).lastInputTokens).toBe(130_000);
        expect(pendingIdleFolds()).toHaveLength(0);
    } finally {
        firstReply.resolve("");
        secondReply.resolve();
        catalog.release();
        jest.useRealTimers();
        try {
            await disposal;
            await f?.cleanup();
        } finally {
            for (const { value } of pendingIdleFolds()) clearTimeout(value);
            cancel.mockRestore();
            schedule.mockRestore();
        }
    }
});

test("legacy cleanup that returns after reload does not arm a sweep timer", async () => {
    const barrier = gate();
    const legacy = spyOn(legacyCleanup, "cleanupLegacyHiddenChildren").mockImplementationOnce(() =>
        barrier.pause(),
    );
    const boot = spyOn(storageGate, "probeV2StorageAtBoot").mockResolvedValueOnce(undefined);
    const f = await oc2ContextFixture(1085, { area, mockStorageBoot: false });
    const interval = spyOn(globalThis, "setInterval");
    const pass = f.pass().catch((error: unknown) => error);
    try {
        await atGate(barrier.entered, pass);
        await f.disposeHook();
        barrier.release();
        await pass;
        expect(
            interval.mock.calls.filter(([, ms]) => ms === HIDDEN_CHILD_SWEEP_INTERVAL_MS),
        ).toEqual([]);
    } finally {
        barrier.release();
        await pass;
        for (const { value } of interval.mock.results) clearInterval(value);
        interval.mockRestore();
        legacy.mockRestore();
        boot.mockRestore();
        await f.cleanup();
    }
});

for (const phase of [
    "before give-up",
    "after give-up",
    "after give-up before timer delivery",
    "after a synchronous cleanup throw crosses the deadline",
] as const) {
    const late = phase !== "before give-up";
    const syncThrow = phase === "after a synchronous cleanup throw crosses the deadline";
    test(`in-flight usage ${late ? `does not write ${phase}` : "writes before give-up"}`, async () => {
        const barrier = gate();
        const storage = pauseStorageProbe(barrier, syncThrow);
        const reply = Promise.withResolvers<string>();
        const workerDone = Promise.withResolvers<void>();
        let now = 0;
        const create = hiddenCompletion.createV2HiddenCompletionExecutor;
        const executor = syncThrow
            ? spyOn(hiddenCompletion, "createV2HiddenCompletionExecutor").mockImplementationOnce(
                  async (...args) => {
                      const real = await create(...args);
                      return {
                          ...real,
                          dispose: () => {
                              void real.dispose();
                              now = 5001;
                              barrier.release();
                              throw new Error("hidden cleanup crossed the deadline");
                          },
                      };
                  },
              )
            : undefined;
        const f = await oc2ContextFixture(1088, {
            area,
            async *eventStream(options) {
                if (!("types" in options) || options.types !== USAGE_EVENT_TYPES) return;
                try {
                    const sessionID = await reply.promise;
                    yield { type: "session.execution.succeeded", data: { sessionID } };
                } finally {
                    workerDone.resolve();
                }
            },
        });
        let disposal: Promise<void> | undefined;
        let releasePool: (() => void) | undefined;
        let clock: ReturnType<typeof spyOn<typeof performance, "now">> | undefined;
        const closeWhenIdle = V2StoreReaderPool.prototype.closeWhenIdle;
        const drain = spyOn(V2StoreReaderPool.prototype, "closeWhenIdle").mockImplementation(
            function (this: V2StoreReaderPool, timeout) {
                if (late) releasePool = this.hold();
                return closeWhenIdle.call(this, timeout);
            },
        );
        try {
            await f.pass();
            f.respond(1, 120_000);
            const tokens = () => getOrCreateSessionMeta(f.db, f.session).lastInputTokens;
            const previous = tokens();
            storage.arm();
            reply.resolve(f.session);
            await barrier.entered;
            jest.useFakeTimers({ doNotFake: ["Date", "setImmediate"] });
            if (syncThrow) {
                clock = spyOn(performance, "now").mockImplementation(() => now);
            } else if (phase === "after give-up before timer delivery") {
                clock = spyOn(performance, "now").mockReturnValue(5001).mockReturnValueOnce(0);
            }
            disposal = f.disposeHook();
            await new Promise<void>((resolve) => setImmediate(resolve));
            if (late) {
                if (!clock) jest.advanceTimersByTime(5000);
                await disposal;
            }
            barrier.release();
            await workerDone.promise;
            await disposal;
            if (late) expect(tokens()).toBe(previous);
            else expect(tokens()).toBeGreaterThan(previous ?? 0);
        } finally {
            reply.resolve(f.session);
            barrier.release();
            releasePool?.();
            drain.mockRestore();
            clock?.mockRestore();
            jest.useRealTimers();
            await disposal;
            storage.restore();
            executor?.mockRestore();
            await f.cleanup();
        }
    });
}

test("compaction holds the pool while waiting for storage", async () => {
    const barrier = gate();
    const storage = pauseStorageProbe(barrier);
    const f = await oc2ContextFixture(1075, { area });
    const drain = watchPoolDrain();
    jest.useFakeTimers({ doNotFake: ["Date", "setImmediate"] });
    storage.arm();
    const pass = f.prepareCompaction();
    let shutdown: Promise<void> | undefined;
    try {
        await atGate(barrier.entered, pass);
        shutdown = f.disposeHook();
        const pool = await atGate(drain.started, shutdown);
        expect(pool.isClosed()).toBe(false);
        barrier.release();
        expect(await pass).toHaveProperty("summary");
        expect(pool.isClosed()).toBe(true);
    } finally {
        barrier.release();
        await Promise.allSettled([pass]);
        jest.advanceTimersByTime(1000);
        await shutdown;
        jest.useRealTimers();
        drain.restore();
        storage.restore();
        await f.cleanup();
    }
});

async function expectExpiredPass(f: Oc2ContextFixture, barrier: Gate, run: () => Promise<unknown>) {
    const drain = watchPoolDrain();
    const interrupt = spyOn(f.hostSession, "interrupt");
    const notice = spyOn(notifications, "pushNotification");
    jest.useFakeTimers({ doNotFake: ["Date", "setImmediate"] });
    const pass = run().catch((error: unknown) => error);
    let shutdown: Promise<void> | undefined;
    try {
        await atGate(barrier.entered, pass);
        shutdown = f.disposeHook();
        const pool = await atGate(drain.started, shutdown);
        jest.advanceTimersByTime(1000);
        await shutdown;
        expect(pool.isClosed()).toBe(false);
        barrier.release();
        expectReload(await pass);
        expect(interrupt).toHaveBeenCalledWith({ sessionID: f.session });
        expect(notice).toHaveBeenCalledWith(
            "toast",
            { message: reloadMessage, variant: "error" },
            f.session,
        );
        expect(f.sessionLogs().some((line) => line.includes(reloadMessage))).toBe(true);
        expect(pool.isClosed()).toBe(true);
    } finally {
        barrier.release();
        await pass;
        await shutdown;
        jest.useRealTimers();
        notice.mockRestore();
        interrupt.mockRestore();
        drain.restore();
    }
}

test("expired compaction stops before reading the watermark after the storage probe", async () => {
    const barrier = gate();
    const storage = pauseStorageProbe(barrier);
    const f = await oc2ContextFixture(1077, { area });
    const readWatermark = spyOn(V2StoreReader.prototype, "latestSequenceForIds");
    try {
        storage.arm();
        await expectExpiredPass(f, barrier, () => f.prepareCompaction());
        expect(readWatermark).not.toHaveBeenCalled();
    } finally {
        readWatermark.mockRestore();
        storage.restore();
        await f.cleanup();
    }
});

test("a reader drain that outlives shutdown still refuses the held compaction without a late log", async () => {
    const hide = gate();
    const create = hiddenCompletion.createV2HiddenCompletionExecutor;
    const executor = spyOn(
        hiddenCompletion,
        "createV2HiddenCompletionExecutor",
    ).mockImplementationOnce(async (...args) => {
        const real = await create(...args);
        return { ...real, dispose: () => hide.pause() };
    });
    const read = gate();
    const storage = pauseStorageProbe(read);
    const f = await oc2ContextFixture(1086, { area });
    const drain = watchPoolDrain();
    const log = spyOn(logger, "log");
    jest.useFakeTimers({ doNotFake: ["setImmediate"] });
    storage.arm();
    const pass = f.prepareCompaction().catch((error: unknown) => error);
    let shutdown: Promise<void> | undefined;
    let returned = false;
    try {
        await atGate(read.entered, pass);
        shutdown = f.disposeHook().then(() => {
            returned = true;
        });
        await atGate(hide.entered, shutdown);
        jest.advanceTimersByTime(5000);
        await new Promise<void>((resolve) => setImmediate(resolve));
        await new Promise<void>((resolve) => setImmediate(resolve));
        expect(returned).toBe(true);
        const pool = await drain.started;
        expect(pool.isClosed()).toBe(false);
        expect(log.mock.calls.map(([line]) => line)).toContain(
            "[magic-context] v2 readerPool cleanup started after the shutdown deadline",
        );
        jest.advanceTimersByTime(1000);
        await new Promise<void>((resolve) => setImmediate(resolve));
        expect(
            log.mock.calls.some(([line]) => line.includes("v2 store reader pool still has")),
        ).toBe(false);
        read.release();
        expectReload(await pass);
        expect(pool.isClosed()).toBe(true);
    } finally {
        hide.release();
        read.release();
        await pass;
        jest.advanceTimersByTime(1000);
        await shutdown;
        jest.useRealTimers();
        log.mockRestore();
        drain.restore();
        storage.restore();
        executor.mockRestore();
        await f.cleanup();
    }
});

const marker =
    "mc:hidden:11111111-1111-4111-8111-111111111111:22222222-2222-4222-8222-222222222222";
const hiddenPrompt = "calibrated prompt";
const child = "ses-reload-child";

async function withDisposingHiddenChild(run: (f: Oc2ContextFixture) => Promise<void>) {
    const f = await oc2ContextFixture(1076, { area });
    const apply = HiddenChildHook.prototype.apply;
    const hook = spyOn(HiddenChildHook.prototype, "apply").mockImplementationOnce(function (
        this: HiddenChildHook,
        draft,
    ) {
        this.registerAttempt(marker, {
            childSessionId: child,
            identity: {
                parentSessionId: f.session,
                directory: process.env.XDG_DATA_HOME!,
                agent: "historian",
                kind: "historian",
                system: "system",
                timeoutMs: 1000,
            },
            request: { body: { parts: [{ type: "text", text: hiddenPrompt }] } },
            shaped: false,
        });
        return apply.call(this, draft);
    });
    const barrier = gate();
    const original = V2StoreReaderPool.prototype.closeWhenIdle;
    const drain = spyOn(V2StoreReaderPool.prototype, "closeWhenIdle").mockImplementation(
        async function (this: V2StoreReaderPool, timeoutMs) {
            const release = this.hold();
            this.close();
            try {
                await barrier.pause();
            } finally {
                release();
            }
            return original.call(this, timeoutMs);
        },
    );
    let shutdown: Promise<void> | undefined;
    try {
        await f.pass();
        shutdown = f.disposeHook();
        await atGate(barrier.entered, shutdown);
        await run(f);
    } finally {
        barrier.release();
        await shutdown;
        drain.mockRestore();
        hook.mockRestore();
        await f.cleanup();
    }
}

function hiddenDraft(draft: SessionContext) {
    draft.sessionID = child;
    draft.agent = "historian";
    draft.messages = [{ role: "user", content: [{ type: "text", text: marker }] }];
}

test("an owned hidden context pass keeps its calibrated prompt during disposal", () =>
    withDisposingHiddenChild(async (f) => {
        const turn = await f.attempt(hiddenDraft);
        expect(turn.error).toBeUndefined();
        expect(turn.draft.messages[0]?.content).toEqual([{ type: "text", text: hiddenPrompt }]);
    }));

test("an owned hidden compaction keeps its run marker during disposal", () =>
    withDisposingHiddenChild(async (f) => {
        expect(await f.prepareCompaction(hiddenDraft)).toHaveProperty("summary", marker);
    }));
