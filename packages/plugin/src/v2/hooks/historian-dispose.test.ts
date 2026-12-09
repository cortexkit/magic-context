import { expect, jest, mock, spyOn, test } from "bun:test";
import { getCompartmentLeaseBlocker } from "../../features/magic-context/compartment-lease";
import { appendCompartments } from "../../features/magic-context/compartment-storage";
import {
    getHistorianFailureState,
    getOrCreateSessionMeta,
    incrementHistorianFailure,
    updateSessionMeta,
} from "../../features/magic-context/storage-meta";
import {
    loadProtectedTailMeta,
    recordHistorianDrainFailure,
} from "../../features/magic-context/storage-meta-persisted";
import * as runner from "../../hooks/magic-context/compartment-runner";
import * as historianRead from "../../hooks/magic-context/raw-historian-read";
import * as rawHistory from "../../hooks/magic-context/read-session-chunk";
import * as v1Reader from "../../hooks/magic-context/read-session-db";
import * as logger from "../../shared/logger";
import { MagicContextRpcServer } from "../../shared/rpc-server";
import * as hiddenCompletion from "../hidden-completion";
import { V2StoreReaderPool } from "../store-reader";
import { oc2ContextFixture } from "./__tests__/oc2-context.fixture";
import { USAGE_EVENT_TYPES } from "./context";

type Fixture = Awaited<ReturnType<typeof oc2ContextFixture>>;

test("continues OpenCode 2 disposal when the historian reader does not stop", async () => {
    const stop = Promise.withResolvers<void>();
    const entered = Promise.withResolvers<void>();
    const create = historianRead.createV2HistorianReader;
    const reader = spyOn(historianRead, "createV2HistorianReader").mockImplementation(
        (...args) => ({
            ...create(...args),
            stop: () => {
                entered.resolve();
                return stop.promise;
            },
        }),
    );
    const f = await oc2ContextFixture(10654, { area: "historian-dispose", historian: true });
    try {
        await f.pass();
        expect(rawHistory.hasRawMessageProvider(f.session)).toBe(true);
        jest.useFakeTimers({ doNotFake: ["setImmediate"] });
        const disposing = f.disposeHook();
        try {
            await entered.promise;
            expect(rawHistory.hasRawMessageProvider(f.session)).toBe(true);
            jest.advanceTimersByTime(1999);
            await new Promise<void>((resolve) => setImmediate(resolve));
            expect(rawHistory.hasRawMessageProvider(f.session)).toBe(true);
            jest.advanceTimersByTime(1);
            await new Promise<void>((resolve) => setImmediate(resolve));
            expect(rawHistory.hasRawMessageProvider(f.session)).toBe(false);
        } finally {
            stop.resolve();
            jest.useRealTimers();
            await disposing;
        }
    } finally {
        reader.mockRestore();
        await f.cleanup();
    }
});

test("a stalled historian reader uses only the shared time left after hidden cleanup", async () => {
    const hidden = Promise.withResolvers<void>();
    const stop = Promise.withResolvers<void>();
    const createHidden = hiddenCompletion.createV2HiddenCompletionExecutor;
    const executor = spyOn(hiddenCompletion, "createV2HiddenCompletionExecutor").mockImplementation(
        async (...args) => ({ ...(await createHidden(...args)), dispose: () => hidden.promise }),
    );
    const createReader = historianRead.createV2HistorianReader;
    const stopReader = mock(() => stop.promise);
    const reader = spyOn(historianRead, "createV2HistorianReader").mockImplementation(
        (...args) => ({
            ...createReader(...args),
            stop: stopReader,
        }),
    );
    const f = await oc2ContextFixture(10655, { area: "historian-dispose", historian: true });
    const settle = spyOn(hiddenCompletion, "settleWithin");
    const log = spyOn(logger, "log");
    const turn = () => new Promise<void>((resolve) => setImmediate(resolve));
    try {
        await f.pass();
        expect(rawHistory.hasRawMessageProvider(f.session)).toBe(true);
        jest.useFakeTimers({ doNotFake: ["setImmediate"] });
        const disposing = f.disposeHook();
        try {
            await turn();
            jest.advanceTimersByTime(4000);
            hidden.resolve();
            await turn();
            expect(stopReader).toHaveBeenCalledTimes(1);
            expect(settle).toHaveBeenCalledWith(stop.promise, 1000);
            jest.advanceTimersByTime(999);
            await turn();
            expect(rawHistory.hasRawMessageProvider(f.session)).toBe(true);
            jest.advanceTimersByTime(1);
            await disposing;
            expect(rawHistory.hasRawMessageProvider(f.session)).toBe(false);
            expect(
                log.mock.calls
                    .map(([line]) => line)
                    .filter((line) => line.includes("historianReader cleanup")),
            ).toEqual(["[magic-context] v2 historianReader cleanup reached the shutdown deadline"]);
            const report = () =>
                log.mock.calls
                    .map(([line]) => line)
                    .filter((line) =>
                        line.includes("historian reader still running after cleanup"),
                    );
            expect(report()).toEqual([]);
            stop.resolve();
            await turn();
            expect(report()).toEqual([]);
        } finally {
            hidden.resolve();
            stop.resolve();
            jest.useRealTimers();
            await disposing;
        }
    } finally {
        log.mockRestore();
        settle.mockRestore();
        reader.mockRestore();
        executor.mockRestore();
        await f.cleanup();
    }
});

test("the historian reader stop still starts directly after hidden cleanup outlasts the deadline", async () => {
    const hidden = Promise.withResolvers<void>();
    const usage = Promise.withResolvers<void>();
    const order: string[] = [];
    const createHidden = hiddenCompletion.createV2HiddenCompletionExecutor;
    const executor = spyOn(hiddenCompletion, "createV2HiddenCompletionExecutor").mockImplementation(
        async (...args) => {
            const instance = await createHidden(...args);
            return {
                ...instance,
                dispose: async () => {
                    order.push("hidden");
                    await hidden.promise;
                    await instance.dispose();
                },
            };
        },
    );
    const createReader = historianRead.createV2HistorianReader;
    const stopReader = mock(async () => {
        order.push("historian reader stop");
    });
    const reader = spyOn(historianRead, "createV2HistorianReader").mockImplementation(
        (...args) => ({
            ...createReader(...args),
            stop: stopReader,
        }),
    );
    const f = await oc2ContextFixture(10656, {
        area: "historian-dispose",
        historian: true,
        async *eventStream({ types }: { signal: AbortSignal; types?: readonly string[] }) {
            if (types === USAGE_EVENT_TYPES) yield await usage.promise;
        },
    });
    const stopRpc = MagicContextRpcServer.prototype.stop;
    const rpc = spyOn(MagicContextRpcServer.prototype, "stop").mockImplementation(function (
        this: MagicContextRpcServer,
    ) {
        order.push("rpc");
        return stopRpc.call(this);
    });
    const drain = spyOn(V2StoreReaderPool.prototype, "closeWhenIdle");
    const logMessage = logger.log;
    const log = spyOn(logger, "log").mockImplementation((...args) => {
        // The stream stays pending after abort, so the join logs when it gives up.
        if (args[0] === "[magic-context] v2 joinUsage cleanup started after the shutdown deadline")
            order.push("join usage");
        logMessage(...args);
    });
    const turn = () => new Promise<void>((resolve) => setImmediate(resolve));
    jest.useFakeTimers({ doNotFake: ["setImmediate"] });
    let returned = false;
    const disposing = f.disposeHook().then(() => {
        returned = true;
    });
    try {
        await turn();
        jest.advanceTimersByTime(4999);
        await turn();
        expect(order).toEqual(["hidden"]);
        expect(returned).toBe(false);

        jest.advanceTimersByTime(1);
        await turn();
        await turn();
        expect(stopReader).toHaveBeenCalledTimes(1);
        expect(order).toEqual(["hidden", "historian reader stop", "join usage", "rpc"]);
        expect(drain).toHaveBeenCalledTimes(1);
        expect(returned).toBe(true);
    } finally {
        hidden.resolve();
        usage.resolve();
        jest.useRealTimers();
        await disposing;
        log.mockRestore();
        drain.mockRestore();
        rpc.mockRestore();
        reader.mockRestore();
        executor.mockRestore();
        await f.cleanup();
    }
});

function captureScheduledHistorian(f: Fixture) {
    const start = runner.startCompartmentAgent;
    const prepareBoundary = mock<NonNullable<Parameters<typeof start>[2]>>();
    let release: (() => void) | undefined;
    const startSpy = spyOn(runner, "startCompartmentAgent").mockImplementation(
        (deps, runAgent, prepare) => {
            if (deps.sessionId !== f.session) return start(deps, runAgent, prepare);
            const timer = spyOn(globalThis, "setTimeout").mockImplementation((handler, delay) => {
                if (typeof handler !== "function" || delay !== 0 || release)
                    throw new Error("expected one deferred historian timer");
                release = () => handler();
                return 0 as unknown as ReturnType<typeof setTimeout>;
            });
            try {
                if (prepare) prepareBoundary.mockImplementation(prepare);
                start(deps, runAgent, prepare ? prepareBoundary : undefined);
            } finally {
                timer.mockRestore();
            }
        },
    );
    f.onCleanup(async () => {
        startSpy.mockRestore();
        release?.();
        await runner.getActiveCompartmentRun(f.session)?.promise;
    });
    return {
        prepareBoundary,
        async schedule() {
            updateSessionMeta(f.db, f.session, { compartmentInProgress: true });
            await f.pass();
            const run = runner.getActiveCompartmentRun(f.session);
            if (!run || !release) throw new Error("historian was not scheduled");
            const resume = release;
            return {
                run,
                resume() {
                    release = undefined;
                    resume();
                },
            };
        },
    };
}

function seedCompartment(f: Fixture) {
    const first = f.rows[0]!;
    appendCompartments(f.db, f.session, [
        {
            sequence: 1,
            startMessage: 1,
            endMessage: 1,
            startMessageId: first.id,
            endMessageId: first.id,
            title: "Earlier work",
            content: "An already summarized request.",
        },
    ]);
}

function runState(f: Fixture) {
    return {
        inProgress: getOrCreateSessionMeta(f.db, f.session).compartmentInProgress,
        failure: getHistorianFailureState(f.db, f.session),
        backoff: loadProtectedTailMeta(f.db, f.session).historianDrainFailureAt,
        drainTokens: loadProtectedTailMeta(f.db, f.session).protectedTailDrainTokens,
    };
}

test("drops the scheduled historian before reading history when its OpenCode 2 instance is disposed", async () => {
    const createExecutor = spyOn(hiddenCompletion, "createV2HiddenCompletionExecutor");
    const f = await oc2ContextFixture(10650, {
        area: "historian-dispose",
        historian: true,
        instructions: false,
    });
    f.onCleanup(() => createExecutor.mockRestore());
    try {
        await f.pass();
        expect(rawHistory.hasRawMessageProvider(f.session)).toBe(true);
        seedCompartment(f);
        const scheduled = captureScheduledHistorian(f);
        const { run, resume } = await scheduled.schedule();
        incrementHistorianFailure(f.db, f.session, "previous provider failure");
        recordHistorianDrainFailure(f.db, f.session);
        const before = runState(f);
        const executor = await createExecutor.mock.results[0]!.value;
        const open = spyOn(executor, "open");
        const attempt = spyOn(executor, "attempt");
        f.onCleanup(() => {
            open.mockRestore();
            attempt.mockRestore();
        });

        await f.restart();
        expect(rawHistory.hasRawMessageProvider(f.session)).toBe(false);
        const readers = observeReaders(f);
        const beforeLogs = f.sessionLogs().length;
        resume();
        await run.promise;
        readers.expectNoReads();
        expect(scheduled.prepareBoundary).not.toHaveBeenCalled();
        expect(open).not.toHaveBeenCalled();
        expect(attempt).not.toHaveBeenCalled();
        expect(runState(f)).toEqual({ ...before, inProgress: false });
        expect(getCompartmentLeaseBlocker(f.db, f.session)).toBeNull();
        expectNoRunErrors(f, beforeLogs);
    } finally {
        await f.cleanup();
    }
});

function observeReaders(f: Fixture) {
    const v1 = spyOn(v1Reader, "withReadOnlySessionDb");
    const v2 = spyOn(V2StoreReaderPool.prototype, "open");
    f.onCleanup(() => {
        v1.mockRestore();
        v2.mockRestore();
    });
    return {
        v1,
        v2,
        expectNoReads() {
            expect(v1).not.toHaveBeenCalled();
            expect(v2).not.toHaveBeenCalled();
        },
    };
}

function expectNoRunErrors(f: Fixture, from: number) {
    expect(f.sessionLogs().slice(from).join("\n")).not.toMatch(
        /tail prime failed|generation mismatch|unhandled rejection|historian failure|warn/i,
    );
}

function runGate() {
    const entered = Promise.withResolvers<void>();
    const released = Promise.withResolvers<void>();
    return {
        async hold<T>(result: T): Promise<Awaited<T>> {
            const settled = await result;
            entered.resolve();
            await released.promise;
            return settled;
        },
        async expectReached(f: Fixture, run: runner.ActiveCompartmentRun) {
            expect({
                reached: await Promise.race([
                    entered.promise.then(() => true),
                    run.promise.then(() => false),
                ]),
                logs: f
                    .sessionLogs()
                    .slice(-6)
                    .filter((line) => line.includes("historian")),
            }).toMatchObject({ reached: true });
        },
        release: released.resolve,
    };
}

async function runnableFixture(seed: number) {
    const f = await oc2ContextFixture(seed, {
        area: "historian-dispose",
        historian: true,
        instructions: false,
    });
    f.compartment(0);
    for (let turn = 0; turn < 4; turn++) {
        f.user(`Continue the review, section ${turn}.`, 2_000);
        f.respond(70);
    }
    f.user("Review the final section next.", 2_000);
    return f;
}

test.each([
    "ordinal preparation",
    "combined worker read",
] as const)("stops history reads if the instance was disposed while awaiting %s", async (stage) => {
    const gate = runGate();
    const create = historianRead.createV2HistorianReader;
    const reader = spyOn(historianRead, "createV2HistorianReader").mockImplementation((...args) => {
        const instance = create(...args);
        return stage === "combined worker read"
            ? { ...instance, read: (...request) => gate.hold(instance.read(...request)) }
            : instance;
    });
    const f = await runnableFixture(stage === "ordinal preparation" ? 10651 : 10652);
    f.onCleanup(() => reader.mockRestore());
    try {
        await f.pass();
        const before = runState(f);
        const scheduled = captureScheduledHistorian(f);
        const { run, resume } = await scheduled.schedule();
        if (stage === "ordinal preparation") {
            const prepare = rawHistory.prepareRawSessionOrdinals;
            const spy = spyOn(rawHistory, "prepareRawSessionOrdinals").mockImplementation(
                (...args) => gate.hold(prepare(...args)),
            );
            f.onCleanup(() => spy.mockRestore());
        }
        const readers = observeReaders(f);
        resume();
        await gate.expectReached(f, run);
        if (stage === "ordinal preparation")
            expect(readers.v2.mock.calls.length).toBeGreaterThan(0);

        const countRuns = () =>
            f.db
                .prepare("SELECT COUNT(*) AS runs FROM historian_runs WHERE session_id = ?")
                .get(f.session);
        const beforeRuns = countRuns();
        await f.restart();
        expect(rawHistory.hasRawMessageProvider(f.session)).toBe(false);
        readers.v1.mockClear();
        readers.v2.mockClear();
        const beforeLogs = f.sessionLogs().length;
        gate.release();
        await run.promise;

        readers.expectNoReads();
        expect(runState(f)).toEqual({ ...before, inProgress: false });
        expectNoRunErrors(f, beforeLogs);
        if (stage === "combined worker read") expect(countRuns()).toEqual(beforeRuns);
    } finally {
        gate.release();
        await f.cleanup();
    }
});

test("an old historian cannot read through the replacement instance's provider for the same session", async () => {
    const createExecutor = spyOn(hiddenCompletion, "createV2HiddenCompletionExecutor");
    const f = await runnableFixture(10653);
    f.onCleanup(() => createExecutor.mockRestore());
    try {
        await f.pass();
        const scheduled = captureScheduledHistorian(f);
        const old = await scheduled.schedule();
        await f.restart();
        await f.pass();
        expect(rawHistory.hasRawMessageProvider(f.session)).toBe(true);

        const readers = observeReaders(f);
        old.resume();
        await old.run.promise;
        readers.expectNoReads();
        expect(scheduled.prepareBoundary).not.toHaveBeenCalled();

        const executor = await createExecutor.mock.results[1]!.value;
        const open = spyOn(executor, "open").mockResolvedValue({ id: "history-child" });
        const attempt = spyOn(executor, "attempt").mockResolvedValue(undefined);
        const collect = spyOn(executor, "collect").mockResolvedValue({
            text: JSON.stringify({
                result: {
                    step: "turn_one",
                    xml: '<compartment start="2" end="3" title="Reviewed"><p1>Reviewed the implementation.</p1></compartment><unprocessed_from>4</unprocessed_from>',
                },
            }),
            usage: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
            lengthCapped: false,
        });
        f.onCleanup(() => {
            open.mockRestore();
            attempt.mockRestore();
            collect.mockRestore();
        });
        const replacement = await scheduled.schedule();
        readers.v2.mockClear();
        replacement.resume();
        await replacement.run.promise;
        expect(readers.v2.mock.calls.length).toBeGreaterThan(0);
        expect(readers.v1).not.toHaveBeenCalled();
        expect(attempt).toHaveBeenCalledTimes(1);
        expect(replacement.run.published, f.sessionLogs().join("\n")).toBe(true);
    } finally {
        await f.cleanup();
    }
});

test("after preparing history, the hidden executor still cancels a reload before the model request", async () => {
    const createExecutor = spyOn(hiddenCompletion, "createV2HiddenCompletionExecutor");
    const f = await runnableFixture(10654);
    const gate = runGate();
    f.onCleanup(() => createExecutor.mockRestore());
    try {
        await f.pass();
        const before = runState(f);
        const executor = await createExecutor.mock.results[0]!.value;
        const originalOpen = executor.open;
        const open = spyOn(executor, "open").mockImplementation(async (request) => {
            await gate.hold(undefined);
            return originalOpen(request);
        });
        const attempt = spyOn(executor, "attempt");
        f.onCleanup(() => {
            open.mockRestore();
            attempt.mockRestore();
        });
        const scheduled = captureScheduledHistorian(f);
        const { run, resume } = await scheduled.schedule();
        resume();
        await gate.expectReached(f, run);
        expect(runState(f).drainTokens).toBeGreaterThan(before.drainTokens);

        await f.restart();
        const logOffset = f.sessionLogs().length;
        gate.release();
        await run.promise;

        expect(attempt).not.toHaveBeenCalled();
        expect(runState(f)).toEqual({ ...before, inProgress: false });
        expectNoRunErrors(f, logOffset);
        expect(
            f.db
                .prepare("SELECT status, failure_reason FROM historian_runs WHERE session_id=?")
                .all(f.session),
        ).toEqual([{ status: "noop", failure_reason: "hidden_instance_disposed" }]);
    } finally {
        gate.release();
        await f.cleanup();
    }
});
