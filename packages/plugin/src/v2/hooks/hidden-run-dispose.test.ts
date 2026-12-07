import { afterEach, expect, jest, spyOn, test } from "bun:test";
import * as configLoader from "../../config";
import { MagicContextConfigSchema } from "../../config/schema/magic-context";
import { acquireLease, releaseLease } from "../../features/magic-context/dreamer/lease";
import {
    getTaskScheduleState,
    writeTaskScheduleState,
} from "../../features/magic-context/dreamer/storage-task-schedule";
import { leaseKeyFor } from "../../features/magic-context/dreamer/task-registry";
import * as scheduler from "../../features/magic-context/dreamer/task-scheduler";
import * as embedding from "../../features/magic-context/memory/embedding";
import { insertMemory } from "../../features/magic-context/memory/storage-memory";
import * as sessionActivity from "../../features/magic-context/session-activity";
import type { BackfillResult } from "../../features/magic-context/session-project-backfill";
import { closeDatabase, openDatabase } from "../../features/magic-context/storage";
import { resetCtxReduceRegisteredGloballyForTest } from "../../hooks/magic-context/ctx-reduce-availability";
import * as bootQuiet from "../../plugin/boot-quiet";
import * as timers from "../../plugin/dream-timer";
import * as embeddingRouting from "../../plugin/embedding-routing";
import { _resetHarnessForTesting } from "../../shared/harness";
import * as logger from "../../shared/logger";
import { MagicContextRpcServer } from "../../shared/rpc-server";
import { cleanupTestTempDir, createTestTempDir } from "../../shared/test-temp-dir";
import { recordHiddenChild } from "../hidden-child-sweep";
import * as hiddenCompletion from "../hidden-completion";
import { setup } from "../server";
import { V2StoreReaderPool } from "../store-reader";
import * as commands from "./commands";
import { USAGE_EVENT_TYPES } from "./context";
import * as dreamTrigger from "./dream-trigger";
import * as embeddingLifecycle from "./embedding-lifecycle";
import * as sessionBackfill from "./session-project-backfill";
import * as storageGate from "./storage-gate";
import type { V2Context } from "./types";
import { UPDATE_EVENT_TYPES } from "./update-check";

/**
 * The plugin disposer is what OpenCode 2 runs when it reloads the plugin. It
 * must cancel the instance's hidden runs before anything else, and must not
 * close the store reader pool under a run that still holds it.
 */

const directories: string[] = [];
const cleanups: Array<() => Promise<void> | void> = [];

afterEach(async () => {
    for (const cleanup of cleanups.splice(0)) await cleanup();
    timers._resetDreamTimerForTests();
    closeDatabase();
    resetCtxReduceRegisteredGloballyForTest();
    _resetHarnessForTesting();
    for (const dir of directories.splice(0)) cleanupTestTempDir(dir);
});

function projectDirectory(): string {
    const { dir } = createTestTempDir("mc-v2-hidden-dispose-");
    directories.push(dir);
    return dir;
}

function fakeHost(directory: string): V2Context {
    return {
        location: { directory },
        agent: { transform: async () => {}, reload: async () => {} },
        model: { list: () => [] },
        storage: { get: async () => undefined, set: async () => {} },
        event: { subscribe: async function* () {} },
        tool: { hook: async () => {} },
        session: {
            remove: async () => {},
            compact: async () => {},
            interrupt: async () => ({ interrupted: true }),
            hook: async () => {},
            get: async () => ({ location: { directory } }),
        },
    } as unknown as V2Context;
}

async function boot(
    onHiddenDispose: () => void | Promise<void>,
    configureHost?: (host: V2Context, db: NonNullable<ReturnType<typeof openDatabase>>) => void,
    dreamsEnabled = false,
    settings: { checks?: boolean; context?: boolean; directory?: string } = {},
) {
    const config = MagicContextConfigSchema.parse({
        auto_update: settings.checks === true,
        enabled: settings.context !== false,
        historian: { disable: true },
        dreamer: { disable: !dreamsEnabled },
        memory: { enabled: false },
        embedding: { provider: "off" },
    });
    const detailed = configLoader.loadPluginConfigDetailed(projectDirectory(), false);
    const load = spyOn(configLoader, "loadPluginConfigDetailed").mockReturnValue({
        ...detailed,
        config,
    });
    const db = openDatabase();
    if (!db) throw new Error("throwaway test store unavailable");
    const probe = spyOn(storageGate, "probeV2StorageAtBoot").mockResolvedValue(db);
    let wired: hiddenCompletion.V2HiddenCompletionOptions | undefined;
    const original = hiddenCompletion.createV2HiddenCompletionExecutor;
    const create = spyOn(hiddenCompletion, "createV2HiddenCompletionExecutor").mockImplementation(
        async (host, options) => {
            wired = options;
            const executor = await original(host, options);
            return {
                ...executor,
                dispose: async () => {
                    await onHiddenDispose();
                    await executor.dispose();
                },
            };
        },
    );
    cleanups.push(() => {
        load.mockRestore();
        probe.mockRestore();
        create.mockRestore();
    });

    const host = fakeHost(settings.directory ?? projectDirectory());
    configureHost?.(host, db);
    const dispose = await setup(host);
    return { db, dispose, wired };
}

test("a pending hidden cleanup cannot prevent RPC stop and reader drain at the shutdown deadline", async () => {
    const hidden = Promise.withResolvers<void>();
    const released = Promise.withResolvers<void>();
    const { dispose } = await boot(async () => {
        try {
            await hidden.promise;
        } finally {
            released.resolve();
        }
    });
    const stop = spyOn(MagicContextRpcServer.prototype, "stop");
    const drain = spyOn(V2StoreReaderPool.prototype, "closeWhenIdle");
    const log = spyOn(logger, "log");
    const cleanupLogs = () =>
        log.mock.calls
            .map(([line]) => line)
            .filter((line) => /cleanup.*shutdown deadline/.test(line));
    jest.useFakeTimers({ doNotFake: ["setImmediate"] });
    let returned = false;
    const shutdown = dispose().then(() => {
        returned = true;
    });
    try {
        await new Promise<void>((resolve) => setImmediate(resolve));
        jest.advanceTimersByTime(4999);
        await new Promise<void>((resolve) => setImmediate(resolve));
        expect(stop).not.toHaveBeenCalled();
        expect(drain).not.toHaveBeenCalled();

        jest.advanceTimersByTime(1);
        await new Promise<void>((resolve) => setImmediate(resolve));
        expect(stop).toHaveBeenCalledTimes(1);
        expect(drain).toHaveBeenCalledTimes(1);
        expect(returned).toBe(true);
        expect(cleanupLogs()).toEqual([
            "[magic-context] v2 hidden cleanup reached the shutdown deadline",
        ]);
        await shutdown;
        hidden.reject(new Error("late cleanup rejection"));
        await released.promise;
        await new Promise<void>((resolve) => setImmediate(resolve));
        expect(cleanupLogs()).toHaveLength(1);
        expect(stop).toHaveBeenCalledTimes(1);
        expect(drain).toHaveBeenCalledTimes(1);
    } finally {
        hidden.resolve();
        await shutdown;
        jest.useRealTimers();
        log.mockRestore();
        drain.mockRestore();
        stop.mockRestore();
    }
});

test.each([
    "before",
    "after",
] as const)("a synchronous cleanup error %s the deadline is logged and later steps run", async (phase) => {
    const { dispose } = await boot(() => {});
    const stopRpc = MagicContextRpcServer.prototype.stop;
    const clock = spyOn(performance, "now");
    let now = 0;
    clock.mockImplementation(() => now);
    const stop = spyOn(MagicContextRpcServer.prototype, "stop").mockImplementationOnce(function (
        this: MagicContextRpcServer,
    ) {
        stopRpc.call(this);
        if (phase === "after") now = 5001;
        throw new Error("late synchronous RPC cleanup error");
    });
    const drain = spyOn(V2StoreReaderPool.prototype, "closeWhenIdle");
    const log = spyOn(logger, "log");
    try {
        await dispose();
        expect(stop).toHaveBeenCalledTimes(1);
        expect(drain).toHaveBeenCalledTimes(1);
        expect(log.mock.calls.map(([line]) => line)).toContain(
            "[magic-context] v2 rpc cleanup failed (Error)",
        );
    } finally {
        clock.mockRestore();
        log.mockRestore();
        drain.mockRestore();
        stop.mockRestore();
    }
});

test.each([
    ["with a context", true],
    ["without a context", false],
] as const)("a stalled update check shares the shutdown budget %s", async (_, withContext) => {
    const entered = Promise.withResolvers<void>();
    const write = Promise.withResolvers<void>();
    const releaseContext = Promise.withResolvers<void>();
    const events: string[] = [];
    const { dispose } = await boot(
        async () => {
            events.push("context disposed");
            await releaseContext.promise;
        },
        (host) => {
            host.storage.set = async (key) => {
                if (key !== "version-check-at") return;
                entered.resolve();
                await write.promise;
            };
            host.event.subscribe = async function* (options) {
                if (options.types !== UPDATE_EVENT_TYPES) return;
                options.signal.addEventListener("abort", () => events.push("check aborted"));
                yield { type: UPDATE_EVENT_TYPES[0] };
            };
        },
        false,
        { checks: true, context: withContext },
    );
    await entered.promise;
    const log = spyOn(logger, "log");
    jest.useFakeTimers({ doNotFake: ["setImmediate"] });
    let returned = false;
    const stopping = dispose().then(() => {
        returned = true;
    });
    const turn = () => new Promise<void>((resolve) => setImmediate(resolve));
    try {
        await turn();
        expect(events).toEqual(
            withContext ? ["check aborted", "context disposed"] : ["check aborted"],
        );
        jest.advanceTimersByTime(4000);
        releaseContext.resolve();
        await turn();
        jest.advanceTimersByTime(999);
        await turn();
        expect(returned).toBe(false);
        jest.advanceTimersByTime(1);
        await turn();
        await turn();
        expect(returned).toBe(true);
        expect(
            log.mock.calls
                .map(([line]) => line)
                .filter((line) => line.includes("cleanup reached the shutdown deadline")),
        ).toEqual(["[magic-context] v2 update check cleanup reached the shutdown deadline"]);
    } finally {
        releaseContext.resolve();
        write.resolve();
        await stopping;
        jest.useRealTimers();
        log.mockRestore();
    }
});

test("a stalled usage join gets only the shutdown budget left by hidden cleanup", async () => {
    const hidden = Promise.withResolvers<void>();
    const stream = Promise.withResolvers<void>();
    const order: string[] = [];
    const { dispose } = await boot(
        async () => {
            order.push("hidden");
            await hidden.promise;
        },
        (host) => {
            host.event.subscribe = async function* (options) {
                if (options.types !== USAGE_EVENT_TYPES) return;
                options.signal.addEventListener("abort", () => order.push("abort usage"));
                await stream.promise;
                throw new Error("late stream error");
            };
        },
    );
    const originalStop = MagicContextRpcServer.prototype.stop;
    const stop = spyOn(MagicContextRpcServer.prototype, "stop").mockImplementation(function (
        this: MagicContextRpcServer,
    ) {
        order.push("rpc");
        return originalStop.call(this);
    });
    const originalDrain = V2StoreReaderPool.prototype.closeWhenIdle;
    const drain = spyOn(V2StoreReaderPool.prototype, "closeWhenIdle").mockImplementation(function (
        this: V2StoreReaderPool,
        ms,
    ) {
        order.push("reader pool");
        return originalDrain.call(this, ms);
    });
    const log = spyOn(logger, "log");
    jest.useFakeTimers({ doNotFake: ["setImmediate"] });
    const shutdown = dispose();
    try {
        await new Promise<void>((resolve) => setImmediate(resolve));
        expect(order).toEqual(["abort usage", "hidden"]);
        jest.advanceTimersByTime(4000);
        hidden.resolve();
        await new Promise<void>((resolve) => setImmediate(resolve));
        jest.advanceTimersByTime(999);
        await new Promise<void>((resolve) => setImmediate(resolve));
        expect(order).toEqual(["abort usage", "hidden"]);
        jest.advanceTimersByTime(1);
        await new Promise<void>((resolve) => setImmediate(resolve));
        expect(order).toEqual(["abort usage", "hidden", "rpc", "reader pool"]);
        await shutdown;
        stream.resolve();
        await new Promise<void>((resolve) => setImmediate(resolve));
        expect(
            log.mock.calls.some(([line]) =>
                /usage subscription failed|joinUsage cleanup failed/.test(line),
            ),
        ).toBe(false);
        expect(order).toEqual(["abort usage", "hidden", "rpc", "reader pool"]);
    } finally {
        hidden.resolve();
        stream.resolve();
        await shutdown;
        jest.useRealTimers();
        log.mockRestore();
        drain.mockRestore();
        stop.mockRestore();
    }
});

test("unstalled disposal keeps the existing cleanup order", async () => {
    const order: string[] = [];
    const { dispose } = await boot(
        () => {
            order.push("hidden");
        },
        (host) => {
            host.event.subscribe = async function* ({ types, signal }) {
                if (types !== USAGE_EVENT_TYPES) return;
                await new Promise<void>((resolve) => {
                    signal.addEventListener(
                        "abort",
                        () => {
                            order.push("abort usage");
                            resolve();
                        },
                        { once: true },
                    );
                });
                order.push("join usage");
            };
        },
    );
    const stop = MagicContextRpcServer.prototype.stop;
    const rpc = spyOn(MagicContextRpcServer.prototype, "stop").mockImplementation(function (
        this: MagicContextRpcServer,
    ) {
        order.push("RPC");
        stop.call(this);
    });
    const closeWhenIdle = V2StoreReaderPool.prototype.closeWhenIdle;
    const pool = spyOn(V2StoreReaderPool.prototype, "closeWhenIdle").mockImplementation(function (
        this: V2StoreReaderPool,
        timeout,
    ) {
        order.push("pool");
        expect(timeout).toBe(1000);
        return closeWhenIdle.call(this, timeout);
    });
    try {
        await dispose();
        expect(order).toEqual(["abort usage", "hidden", "join usage", "RPC", "pool"]);
    } finally {
        pool.mockRestore();
        rpc.mockRestore();
    }
});

test("repeated disposal does not repeat hidden cleanup", async () => {
    let hiddenCalls = 0;
    const { dispose } = await boot(() => {
        hiddenCalls++;
    });
    await dispose();
    await dispose();
    expect(hiddenCalls).toBe(1);
});

test("the disposer cancels hidden runs first and leaves the reader pool to a run that holds it", async () => {
    const order: string[] = [];
    const { dispose, wired } = await boot(() => {
        order.push("hidden-runs-cancelled");
    });
    expect(wired?.holdStore).toBeDefined();
    if (!wired?.holdStore) return;
    const options = wired;
    // A hidden run in flight holds the pool from open to close.
    const release = wired.holdStore();
    const readFailure = (): string => {
        try {
            options.openReader().close?.();
            return "opened";
        } catch (error) {
            return String(error);
        }
    };

    const originalStop = MagicContextRpcServer.prototype.stop;
    const stop = spyOn(MagicContextRpcServer.prototype, "stop").mockImplementation(function (
        this: MagicContextRpcServer,
    ) {
        order.push("rpc stopped");
        return originalStop.call(this);
    });
    const originalDrain = V2StoreReaderPool.prototype.closeWhenIdle;
    const drain = spyOn(V2StoreReaderPool.prototype, "closeWhenIdle").mockImplementation(function (
        this: V2StoreReaderPool,
        ms,
    ) {
        order.push("reader pool drain");
        return originalDrain.call(this, ms);
    });
    try {
        await dispose();
        expect(order).toEqual(["hidden-runs-cancelled", "rpc stopped", "reader pool drain"]);
        // The missing database can fail a read. The pool must still accept the holder.
        expect(readFailure()).not.toContain("Store reader pool is closed");
        release();
        expect(readFailure()).toContain("Store reader pool is closed");
    } finally {
        release();
        drain.mockRestore();
        stop.mockRestore();
    }
});

function watchShutdown(dispose: () => Promise<void>) {
    let returned = false;
    const done = dispose().then(() => {
        returned = true;
    });
    return {
        done,
        async deadline() {
            await new Promise<void>((resolve) => setImmediate(resolve));
            jest.advanceTimersByTime(5000);
            await new Promise<void>((resolve) => setImmediate(resolve));
            expect(returned).toBe(true);
        },
    };
}

test.each([
    ["before give-up", "budget"],
    ["after give-up", "timer"],
    ["after give-up before timer delivery", "clock"],
] as const)("a sweep handles a failed removal %s", async (_phase, boundary) => {
    const late = boundary !== "budget";
    const remove = Promise.withResolvers<void>();
    const removals: string[] = [];
    const prefix = `sweep-${boundary}`;
    const log = spyOn(logger, "log");
    cleanups.push(() => log.mockRestore());
    const { db, dispose } = await boot(
        () => {},
        (host, database) => {
            for (const id of [`${prefix}-a`, `${prefix}-b`])
                recordHiddenChild(database, {
                    id,
                    directory: host.location.directory,
                    created_at: 0,
                });
            host.session.remove = async ({ sessionID }) => {
                removals.push(sessionID);
                await remove.promise;
            };
        },
    );
    const drain = spyOn(V2StoreReaderPool.prototype, "closeWhenIdle");
    const rows = () =>
        db
            .prepare("SELECT value FROM schema_migrations_meta WHERE key GLOB ? ORDER BY key")
            .all(`hidden_child:${prefix}-*`);
    const previous = rows();
    jest.useFakeTimers({ doNotFake: ["setImmediate"] });
    const clock =
        boundary === "clock"
            ? spyOn(performance, "now").mockReturnValue(5001).mockReturnValueOnce(0)
            : undefined;
    const shutdown = watchShutdown(dispose);
    try {
        expect(removals).toEqual([`${prefix}-a`]);
        if (boundary === "timer") await shutdown.deadline();
        else if (clock) await shutdown.done;
        else await new Promise<void>((resolve) => setImmediate(resolve));
        remove.reject(new Error("native removal failure"));
        await shutdown.done;
        await new Promise<void>((resolve) => setImmediate(resolve));
        expect(drain).toHaveBeenCalledTimes(1);
        if (late) expect(rows()).toEqual(previous);
        else {
            expect(rows()[0]).toEqual({
                value: expect.stringContaining('"failed_at":'),
            });
            expect(rows()[1]).toEqual(previous[1]);
        }
        expect(removals).toEqual([`${prefix}-a`]);
        expect(log.mock.calls.some(([line]) => /sweep (deferred|failed)/.test(line))).toBe(!late);
    } finally {
        remove.resolve();
        await shutdown.done;
        db.prepare("DELETE FROM schema_migrations_meta WHERE key GLOB ?").run(
            `hidden_child:${prefix}-*`,
        );
        clock?.mockRestore();
        jest.useRealTimers();
        drain.mockRestore();
    }
});

test("a given-up setup backfill cannot start activity discovery after setup cleanup", async () => {
    const remove = Promise.withResolvers<void>();
    const discovery = Promise.withResolvers<BackfillResult>();
    const entered = Promise.withResolvers<void>();
    const callbacks: Array<() => void> = [];
    const quiet = spyOn(bootQuiet, "scheduleAfterBootQuiet").mockImplementation((callback) => {
        callbacks.push(callback);
        return setTimeout(() => {}, bootQuiet.BOOT_QUIET_MS);
    });
    const timer = spyOn(timers, "startDreamScheduleTimer").mockResolvedValueOnce(undefined);
    const backfill = spyOn(sessionBackfill, "runV2SessionProjectBackfill").mockReturnValueOnce(
        discovery.promise,
    );
    const activity = spyOn(sessionActivity, "backfillSessionActivity").mockResolvedValue(undefined);
    const setupError = new Error("setup command registration failed");
    const command = spyOn(commands, "registerV2Commands").mockImplementationOnce(async () => {
        for (const callback of callbacks) callback();
        entered.resolve();
        throw setupError;
    });
    const drain = spyOn(V2StoreReaderPool.prototype, "closeWhenIdle");
    const finished: BackfillResult = {
        status: "completed",
        totalSessions: 0,
        alreadyMappedSessions: 0,
        unmappedSessions: 0,
        backfilledSessions: 0,
        skippedDeadDirectories: 0,
        skippedEmptyDirectories: 0,
        durationMs: 0,
    };
    jest.useFakeTimers({ doNotFake: ["setImmediate"] });
    let bootError: unknown;
    const starting = boot(
        () => {},
        (host, db) => {
            recordHiddenChild(db, {
                id: "sweep-before-backfill",
                directory: host.location.directory,
                created_at: 0,
            });
            host.session.remove = async () => remove.promise;
        },
    ).catch((error: unknown) => {
        bootError = error;
    });
    try {
        await Promise.race([
            entered.promise,
            starting.then(() => {
                throw bootError;
            }),
        ]);
        await new Promise<void>((resolve) => setImmediate(resolve));
        expect(backfill).toHaveBeenCalledTimes(1);
        jest.advanceTimersByTime(4000);
        remove.resolve();
        await new Promise<void>((resolve) => setImmediate(resolve));
        jest.advanceTimersByTime(1000);
        await new Promise<void>((resolve) => setImmediate(resolve));
        expect(bootError).toBe(setupError);
        expect(drain).toHaveBeenCalledTimes(1);
        discovery.resolve(finished);
        await new Promise<void>((resolve) => setImmediate(resolve));
        expect(activity).not.toHaveBeenCalled();
    } finally {
        remove.resolve();
        discovery.resolve(finished);
        await starting;
        jest.useRealTimers();
        drain.mockRestore();
        command.mockRestore();
        activity.mockRestore();
        backfill.mockRestore();
        timer.mockRestore();
        quiet.mockRestore();
    }
});

test("a given-up dream event lookup cannot start a scheduled run or read source history", async () => {
    const enter = Promise.withResolvers<void>();
    const lookup = Promise.withResolvers<void>();
    let reads = 0;
    const rootSessionActivity = () => {
        reads += 1;
        return new Map<string, number>();
    };
    const start = dreamTrigger.startDreamTrigger;
    const trigger = spyOn(dreamTrigger, "startDreamTrigger").mockImplementation((host, args) =>
        start(host, { ...args, openReader: () => ({ rootSessionActivity, close() {} }) }),
    );
    const schedule = spyOn(scheduler, "runDueTasksForProject");
    const { dispose } = await boot(
        () => {},
        (host) => {
            const get = host.session.get;
            host.session.get = async (options) => {
                if (options.sessionID === "dream-event") {
                    enter.resolve();
                    await lookup.promise;
                }
                return get(options);
            };
            host.event.subscribe = async function* (options) {
                if (options.types === dreamTrigger.DREAM_EVENT_TYPES)
                    yield {
                        type: "session.execution.succeeded",
                        data: { sessionID: "dream-event" },
                    };
            };
        },
        true,
    );
    await enter.promise;
    const drain = spyOn(V2StoreReaderPool.prototype, "closeWhenIdle");
    jest.useFakeTimers({ doNotFake: ["setImmediate"] });
    const shutdown = watchShutdown(dispose);
    try {
        await shutdown.deadline();
        expect(drain).toHaveBeenCalledTimes(1);
        lookup.resolve();
        await new Promise<void>((resolve) => setImmediate(resolve));
        expect(reads).toBe(0);
        expect(schedule).not.toHaveBeenCalled();
    } finally {
        lookup.resolve();
        await shutdown.done;
        jest.useRealTimers();
        drain.mockRestore();
        schedule.mockRestore();
        trigger.mockRestore();
    }
});

test("a scheduled run releases its lease unchanged after reload and the next instance retries it", async () => {
    const enter = Promise.withResolvers<void>();
    const currentRead = Promise.withResolvers<void>();
    const finished = Promise.withResolvers<number>();
    const projectIdentity = "git:reload-probe";
    const task = "verify";
    const schedule = "0 3 * * *";
    const runs: string[] = [];
    const schedulerPass = scheduler.runDueTasksForProject;
    const scheduleSpy = spyOn(scheduler, "runDueTasksForProject").mockImplementationOnce(
        async (args) => {
            const result = await schedulerPass({
                ...args,
                projectIdentity,
                projectMemoryEnabled: true,
                tasks: [{ task, schedule, timeoutMinutes: 20 }],
                executor: async () => {
                    runs.push("old read started");
                    enter.resolve();
                    await currentRead.promise;
                    runs.push("old read finished");
                    return { status: "failed", transient: true, error: "old executor disposed" };
                },
            });
            finished.resolve(result);
            return result;
        },
    );
    const start = dreamTrigger.startDreamTrigger;
    const trigger = spyOn(dreamTrigger, "startDreamTrigger").mockImplementation((host, args) =>
        start(host, {
            ...args,
            openReader: () => ({ rootSessionActivity: () => new Map(), close() {} }),
        }),
    );
    const { db, dispose } = await boot(
        () => {},
        (host, db) => {
            insertMemory(db, {
                projectPath: projectIdentity,
                category: "PROJECT_RULES",
                content: "Keep the due task.",
            });
            writeTaskScheduleState(db, {
                projectPath: projectIdentity,
                task,
                schedule,
                nextDueAt: Date.now() - 1000,
                lastRunAt: null,
                lastStatus: null,
                lastError: null,
                retryCount: 0,
            });
            host.event.subscribe = async function* (options) {
                if (options.types === dreamTrigger.DREAM_EVENT_TYPES)
                    yield {
                        type: dreamTrigger.DREAM_EVENT_TYPES[0],
                        data: { sessionID: "dream-event" },
                    };
            };
        },
        true,
    );
    await enter.promise;
    const before = getTaskScheduleState(db, projectIdentity, task);
    const next = () =>
        schedulerPass({
            db,
            projectIdentity,
            tasks: [{ task, schedule, timeoutMinutes: 20 }],
            executor: async () => {
                runs.push("new run");
                return { status: "completed" };
            },
        });
    jest.useFakeTimers({ doNotFake: ["setImmediate"] });
    const shutdown = watchShutdown(dispose);
    try {
        await shutdown.deadline();
        await next();
        expect(runs).toEqual(["old read started"]);
        currentRead.resolve();
        await finished.promise;
        expect(getTaskScheduleState(db, projectIdentity, task)).toEqual(before);
        const key = leaseKeyFor(task, projectIdentity);
        expect(acquireLease(db, "next instance", key)).toBe(true);
        releaseLease(db, "next instance", key);
        await next();
        expect(runs).toEqual(["old read started", "old read finished", "new run"]);
    } finally {
        currentRead.resolve();
        await finished.promise;
        await shutdown.done;
        jest.useRealTimers();
        scheduleSpy.mockRestore();
        trigger.mockRestore();
    }
});

test("a given-up maintenance registration still releases its own timer registration once", async () => {
    const registration = Promise.withResolvers<() => void>();
    let releases = 0;
    const timer = spyOn(timers, "startDreamScheduleTimer").mockReturnValueOnce(
        registration.promise,
    );
    const { dispose } = await boot(() => {});
    const drain = spyOn(V2StoreReaderPool.prototype, "closeWhenIdle");
    jest.useFakeTimers({ doNotFake: ["setImmediate"] });
    const shutdown = watchShutdown(dispose);
    try {
        await shutdown.deadline();
        expect(drain).toHaveBeenCalledTimes(1);
        expect(releases).toBe(0);
        registration.resolve(() => {
            releases += 1;
        });
        await new Promise<void>((resolve) => setImmediate(resolve));
        expect(releases).toBe(1);
    } finally {
        registration.resolve(() => {});
        await shutdown.done;
        jest.useRealTimers();
        drain.mockRestore();
        timer.mockRestore();
    }
});

test("given-up embeddings release late ownership without delaying the reader drain", async () => {
    const registration = Promise.withResolvers<void>();
    const entered = Promise.withResolvers<void>();
    const scope = spyOn(embeddingLifecycle, "createV2EmbeddingScope");
    const { db, dispose } = await boot(() => {});
    const actual = scope.mock.results[0]?.value;
    if (!actual) throw new Error("embedding scope was not constructed");
    const route = embeddingRouting.resolveEmbeddingRouting;
    const routing = spyOn(embeddingRouting, "resolveEmbeddingRouting").mockImplementationOnce(
        async (...args) => {
            const result = await route(...args);
            entered.resolve();
            await registration.promise;
            return result;
        },
    );
    const register = spyOn(embedding, "registerProjectEmbedding");
    const pending = actual.ensureRegistered(projectDirectory(), db);
    await Promise.race([
        entered.promise,
        pending.then(() => {
            throw new Error("routing was not called");
        }),
    ]);
    const drain = spyOn(V2StoreReaderPool.prototype, "closeWhenIdle");
    jest.useFakeTimers({ doNotFake: ["setImmediate"] });
    const shutdown = watchShutdown(dispose);
    try {
        await shutdown.deadline();
        expect(drain).toHaveBeenCalledTimes(1);
        registration.resolve();
        await pending;
        expect(register).not.toHaveBeenCalled();
        expect(scope).toHaveBeenCalledTimes(1);
    } finally {
        registration.resolve();
        await shutdown.done;
        jest.useRealTimers();
        drain.mockRestore();
        register.mockRestore();
        routing.mockRestore();
        scope.mockRestore();
    }
});
