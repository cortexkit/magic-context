import { afterEach, describe, expect, jest, spyOn, test } from "bun:test";
import { join } from "node:path";
import * as configLoader from "../../config";
import { MagicContextConfigSchema } from "../../config/schema/magic-context";
import { acquireLease, releaseLease } from "../../features/magic-context/dreamer/lease";
import { getDreamRuns } from "../../features/magic-context/dreamer/storage-dream-runs";
import {
    getTaskScheduleState,
    writeTaskScheduleState,
} from "../../features/magic-context/dreamer/storage-task-schedule";
import { leaseKeyFor } from "../../features/magic-context/dreamer/task-registry";
import * as scheduler from "../../features/magic-context/dreamer/task-scheduler";
import { resolveProjectIdentityForSession } from "../../features/magic-context/memory/project-identity";
import { insertMemory } from "../../features/magic-context/memory/storage-memory";
import { closeDatabase, openDatabase } from "../../features/magic-context/storage";
import { resetCtxReduceRegisteredGloballyForTest } from "../../hooks/magic-context/ctx-reduce-availability";
import { BOOT_QUIET_MS, setBootQuietPeriodForTests } from "../../plugin/boot-quiet";
import {
    _getDreamTimerStateForTests,
    _resetDreamTimerForTests,
    _setDreamTimerStagesForTests,
} from "../../plugin/dream-timer";
import { _resetHarnessForTesting } from "../../shared/harness";
import * as logger from "../../shared/logger";
import { MagicContextRpcServer } from "../../shared/rpc-server";
import { Database, type Statement } from "../../shared/sqlite";
import { isolatedTestGitEnv } from "../../shared/test-git-env";
import { cleanupTestTempDir, createTestTempDir } from "../../shared/test-temp-dir";
import * as hiddenCompletion from "../hidden-completion";
import { setup } from "../server";
import { V2StoreReader, V2StoreReaderPool } from "../store-reader";
import * as commands from "./commands";
import { registerContext } from "./context";
import { findV2DreamParentSession } from "./dream-timer";
import { DREAM_EVENT_TYPES } from "./dream-trigger";
import * as embeddings from "./embedding-lifecycle";
import * as backfill from "./session-project-backfill";
import * as storageGate from "./storage-gate";
import type { V2Context } from "./types";

/**
 * OpenCode 2 calls only `setup`, never the OpenCode 1 `server` function that
 * registers the dream schedule timer. These tests pin that the v2 lane
 * registers its project with the process-wide timer and that a context's
 * cleanup (what OpenCode 2 runs when a location shuts down) takes it off again.
 */

const directories: string[] = [];
const disposers: Array<() => Promise<void>> = [];

afterEach(async () => {
    for (const dispose of disposers.splice(0)) await dispose().catch(() => {});
    _resetDreamTimerForTests();
    closeDatabase();
    resetCtxReduceRegisteredGloballyForTest();
    _resetHarnessForTesting();
    for (const dir of directories.splice(0)) cleanupTestTempDir(dir);
});

function projectDirectory(): string {
    const { dir } = createTestTempDir("mc-v2-dream-timer-");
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

/** A configuration with the dreamer on, and nothing else that starts background work. */
function mockConfig(dreamer: { disable: boolean }, gitIndexing = false) {
    const config = MagicContextConfigSchema.parse({
        auto_update: false,
        historian: { disable: true },
        dreamer,
        memory: { enabled: false, git_commit_indexing: { enabled: gitIndexing } },
        embedding: { provider: "off" },
    });
    const detailed = configLoader.loadPluginConfigDetailed(projectDirectory(), false);
    const load = spyOn(configLoader, "loadPluginConfigDetailed");
    disposers.push(async () => load.mockRestore());
    load.mockReturnValue({
        ...detailed,
        config,
    });
    // Storage opens at boot, so the dreamer's carrier is wired during setup.
    const db = openDatabase();
    if (!db) throw new Error("throwaway test store unavailable");
    const probe = spyOn(storageGate, "probeV2StorageAtBoot");
    disposers.push(async () => probe.mockRestore());
    probe.mockResolvedValue(db);
    return config;
}

describe("OpenCode 2 dream schedule timer registration", () => {
    for (const source of ["timer", "event trigger"] as const) {
        test(`a scheduled retrospective from the ${source} stops after its first SQL page on reload`, async () => {
            mockConfig({ disable: false });
            const directory = projectDirectory();
            const project = resolveProjectIdentityForSession(directory);
            if (!project) throw new Error("test directory has no project identity");
            const path = join(directory, "opencode.db");
            const native = new Database(path);
            try {
                native.exec(`CREATE TABLE session_v2(id TEXT PRIMARY KEY, parent_id TEXT, metadata TEXT, directory TEXT);
                    CREATE TABLE session_message(session_id TEXT, type TEXT, time_created INTEGER);
                    WITH RECURSIVE ids(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM ids WHERE i<501)
                    INSERT INTO session_v2 SELECT printf('root-%03d', i), NULL, '{}', '' FROM ids`);
                native.prepare("UPDATE session_v2 SET directory = ?").run(directory);
                native
                    .prepare("INSERT INTO session_message SELECT id, 'user', ? FROM session_v2")
                    .run(Date.now());
            } finally {
                native.close();
            }
            const previousPath = process.env.OPENCODE_DB;
            process.env.OPENCODE_DB = path;
            disposers.unshift(async () => {
                if (previousPath === undefined) delete process.env.OPENCODE_DB;
                else process.env.OPENCODE_DB = previousPath;
            });
            const db = openDatabase()!;
            const task = "retrospective";
            const schedule = "0 3 * * *";
            const leaseKey = leaseKeyFor(task, project);
            const done = Promise.withResolvers<number>();
            const realPass = scheduler.runDueTasksForProject;
            const pass = spyOn(scheduler, "runDueTasksForProject");
            disposers.unshift(async () => pass.mockRestore());
            pass.mockImplementationOnce(async (args) => {
                const result = await realPass({
                    ...args,
                    projectMemoryEnabled: true,
                    tasks: [{ task, schedule, timeoutMinutes: 5, model: "provider/model" }],
                });
                done.resolve(result);
                return result;
            });
            const reader = V2StoreReader.prototype as unknown as {
                prepare(sql: string): Statement;
            };
            const prepare = reader.prepare;
            const pages: number[] = [];
            let leaseHeld = false;
            let dispose: (() => Promise<void>) | undefined;
            let stopping: Promise<void> | undefined;
            const statements = spyOn(reader, "prepare");
            disposers.unshift(async () => statements.mockRestore());
            statements.mockImplementation(function (this: V2StoreReader, sql) {
                const statement = prepare.call(this, sql);
                if (!sql.includes("SELECT MAX(time_created) FROM session_message"))
                    return statement;
                return {
                    ...statement,
                    all(...ids: unknown[]) {
                        const rows = statement.all(...ids);
                        if (ids.length === 1 && ids[0] === "dream-event") return rows;
                        pages.push(ids.length);
                        if (pages.length === 1) {
                            const acquired = acquireLease(db, "replacement", leaseKey);
                            if (acquired) releaseLease(db, "replacement", leaseKey);
                            leaseHeld = !acquired;
                            setImmediate(() => {
                                stopping = dispose?.();
                            });
                        }
                        return rows;
                    },
                };
            });
            const lines = spyOn(logger, "log");
            disposers.unshift(async () => lines.mockRestore());
            const restoreStages = _setDreamTimerStagesForTests({
                runMessageHistoryMaintenance: async () => {},
            });
            disposers.unshift(async () => restoreStages());
            const event = Promise.withResolvers<void>();
            const host = fakeHost(directory);
            if (source === "event trigger") {
                host.event.subscribe = async function* ({ types }) {
                    if (types !== DREAM_EVENT_TYPES) return;
                    await event.promise;
                    yield { type: DREAM_EVENT_TYPES[0], data: { sessionID: "dream-event" } };
                };
            }
            jest.useFakeTimers({ doNotFake: ["setImmediate"] });
            disposers.unshift(async () => {
                jest.useRealTimers();
            });
            setBootQuietPeriodForTests(Date.now());
            disposers.unshift(async () => {
                setBootQuietPeriodForTests(null);
            });
            try {
                dispose = await setup(host);
                insertMemory(db, {
                    projectPath: project,
                    category: "PROJECT_RULES",
                    content: "Keep this project active.",
                });
                db.prepare(`WITH RECURSIVE ids(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM ids WHERE i<501)
                    INSERT OR REPLACE INTO session_projects (session_id, harness, project_path, updated_at)
                    SELECT printf('root-%03d', i), 'opencode2', ?, 0 FROM ids`).run(project);
                writeTaskScheduleState(db, {
                    projectPath: project,
                    task,
                    schedule,
                    nextDueAt: Date.now() - 1,
                    lastRunAt: null,
                    lastStatus: null,
                    lastError: null,
                    retryCount: 0,
                });
                const before = getTaskScheduleState(db, project, task);
                if (source === "timer") {
                    jest.advanceTimersByTime(15 * 60 * 1000);
                } else event.resolve();
                const ran = await done.promise;
                await new Promise<void>((resolve) => setImmediate(resolve));
                await stopping;
                expect(pages).toEqual([500]);
                expect(leaseHeld).toBe(true);
                expect(getDreamRuns(db, project)).toEqual([]);
                expect(getTaskScheduleState(db, project, task)).toEqual(before);
                expect(ran).toBe(0);
                expect(
                    lines.mock.calls.some(([line]) =>
                        String(line).includes("task retrospective failed"),
                    ),
                ).toBe(false);
                expect(acquireLease(db, "replacement", leaseKey)).toBe(true);
                releaseLease(db, "replacement", leaseKey);
            } finally {
                event.resolve();
                await dispose?.();
            }
        });
    }
    test.each([
        "hung",
        "rejected",
    ] as const)("a %s agent reload does not poison the next hidden run", async (failure) => {
        mockConfig({ disable: false });
        const directory = projectDirectory();
        const host = fakeHost(directory);
        host.app = { version: "2.3.0" };
        const ready = Promise.withResolvers<hiddenCompletion.V2HiddenCompletionExecutor>();
        const createExecutor = hiddenCompletion.createV2HiddenCompletionExecutor;
        const capture = spyOn(
            hiddenCompletion,
            "createV2HiddenCompletionExecutor",
        ).mockImplementation(async (...args) => {
            const executor = await createExecutor(...args);
            ready.resolve(executor);
            return executor;
        });
        const entered = Promise.withResolvers<void>();
        const reloadError = new Error("agent reload rejected");
        const reload = spyOn(host.agent, "reload")
            .mockImplementationOnce(() => {
                entered.resolve();
                return failure === "hung" ? new Promise(() => {}) : Promise.reject(reloadError);
            })
            .mockResolvedValue(undefined);
        let children = 0;
        host.session.create = (async () => ({
            id: `reload-test-child-${++children}`,
        })) as typeof host.session.create;
        jest.useFakeTimers({ doNotFake: ["setImmediate"] });
        const duties = await registerContext(host);
        const executor = await ready.promise;
        const identity = {
            agent: "historian",
            kind: "historian",
            system: "test",
            model: "mock/cheap",
            timeoutMs: 100,
            title: "reload test",
            directory,
        } as const;
        const opening = executor.open(identity);
        void opening.catch(() => {});
        try {
            await entered.promise;
            if (failure === "hung") {
                jest.advanceTimersByTime(identity.timeoutMs);
                await expect(opening).rejects.toThrow("reloading the hidden agent");
            } else {
                await expect(opening).rejects.toBe(reloadError);
            }
            expect(children).toBe(0);
            const next = await executor.open(identity);
            expect(reload).toHaveBeenCalledTimes(2);
            expect(next.id).toBe("reload-test-child-1");
            await executor.close(next, {
                promptSettled: false,
                privacySensitive: true,
                context: "test",
                log() {},
            });
        } finally {
            await duties?.dispose();
            reload.mockRestore();
            capture.mockRestore();
            jest.useRealTimers();
        }
    });
    test("normal disposal logs only the class of a failing step and still closes the pool", async () => {
        mockConfig({ disable: false });
        const lines = spyOn(logger, "log");
        const create = hiddenCompletion.createV2HiddenCompletionExecutor;
        const hidden = spyOn(
            hiddenCompletion,
            "createV2HiddenCompletionExecutor",
        ).mockImplementation(async (...args) => {
            const executor = await create(...args);
            executor.dispose = async () => {
                throw new TypeError("private host detail");
            };
            return executor;
        });
        const pool = spyOn(V2StoreReaderPool.prototype, "closeWhenIdle");
        try {
            const duties = await registerContext(fakeHost(projectDirectory()));
            await expect(duties?.dispose()).resolves.toBeUndefined();
            expect(pool).toHaveBeenCalledTimes(1);
            expect(
                lines.mock.calls.filter(([line]) => String(line).includes("cleanup failed")),
            ).toEqual([["[magic-context] v2 hidden cleanup failed (TypeError)"]]);
        } finally {
            pool.mockRestore();
            hidden.mockRestore();
            lines.mockRestore();
        }
    });

    test("normal disposal leaves the scheduled backfill in place", async () => {
        mockConfig({ disable: false });
        jest.useFakeTimers();
        setBootQuietPeriodForTests(Date.now());
        const run = spyOn(backfill, "runV2SessionProjectBackfill").mockImplementation(
            () => new Promise(() => {}),
        );
        try {
            const duties = await registerContext(fakeHost(projectDirectory()));
            await duties?.dispose();
            expect(run).not.toHaveBeenCalled();
            jest.advanceTimersByTime(BOOT_QUIET_MS);
            expect(run).toHaveBeenCalledTimes(1);
        } finally {
            run.mockRestore();
            setBootQuietPeriodForTests(null);
            jest.useRealTimers();
        }
    });

    test("failed setup waits for usage to join before stopping RPC, releasing embeddings and rejecting", async () => {
        mockConfig({ disable: false });
        const host = fakeHost(projectDirectory());
        const usageAborted = Promise.withResolvers<void>();
        const finishUsage = Promise.withResolvers<void>();
        let workers = 0;
        host.event.subscribe = async function* ({ signal }) {
            const usage = ++workers === 2;
            const ended = Promise.withResolvers<void>();
            signal.addEventListener("abort", () => ended.resolve(), { once: true });
            await ended.promise;
            if (usage) {
                usageAborted.resolve();
                await finishUsage.promise;
            }
        };
        const stop = spyOn(MagicContextRpcServer.prototype, "stop");
        const createScope = embeddings.createV2EmbeddingScope;
        let releaseCount = 0;
        const scope = spyOn(embeddings, "createV2EmbeddingScope").mockImplementation((...args) => {
            const owned = createScope(...args);
            const dispose = owned.dispose;
            owned.dispose = () => {
                releaseCount++;
                return dispose();
            };
            return owned;
        });
        const failure = new Error("command registration rejected");
        const register = spyOn(commands, "registerV2Commands").mockRejectedValue(failure);
        const opening = registerContext(host);
        let rejected = false;
        void opening.catch(() => {
            rejected = true;
        });
        try {
            await usageAborted.promise;
            await new Promise<void>((resolve) => setImmediate(resolve));
            expect(rejected).toBe(false);
            expect(stop).not.toHaveBeenCalled();
            expect(releaseCount).toBe(0);
            finishUsage.resolve();
            await expect(opening).rejects.toBe(failure);
            expect(stop).toHaveBeenCalledTimes(1);
            expect(releaseCount).toBe(1);
        } finally {
            finishUsage.resolve();
            await opening.catch(() => {});
            register.mockRestore();
            scope.mockRestore();
            stop.mockRestore();
        }
    });

    test("failed setup gives up a running backfill at the shutdown deadline", async () => {
        mockConfig({ disable: false });
        jest.useFakeTimers({ doNotFake: ["setImmediate"] });
        setBootQuietPeriodForTests(0);
        const ready = Promise.withResolvers<void>();
        const registration = Promise.withResolvers<boolean>();
        const register = spyOn(commands, "registerV2Commands").mockImplementation(() => {
            ready.resolve();
            return registration.promise;
        });
        const run = spyOn(backfill, "runV2SessionProjectBackfill").mockImplementation(
            () => new Promise(() => {}),
        );
        const pool = spyOn(V2StoreReaderPool.prototype, "closeWhenIdle");
        const lines = spyOn(logger, "log");
        const opening = registerContext(fakeHost(projectDirectory()));
        let failure: unknown;
        void opening.catch((error) => {
            failure = error;
        });
        try {
            await ready.promise;
            jest.advanceTimersByTime(1);
            expect(run).toHaveBeenCalledTimes(1);
            const original = new Error("command registration rejected");
            registration.reject(original);
            const flush = () => new Promise<void>((resolve) => setImmediate(resolve));
            await flush();
            jest.advanceTimersByTime(4_999);
            await flush();
            expect(failure).toBeUndefined();
            expect(pool).not.toHaveBeenCalled();
            jest.advanceTimersByTime(1);
            await flush();
            expect(failure).toBe(original);
            expect(pool).toHaveBeenCalledTimes(1);
            expect(
                lines.mock.calls.filter(([line]) =>
                    String(line).includes("backfill cleanup reached the shutdown deadline"),
                ),
            ).toEqual([["[magic-context] v2 backfill cleanup reached the shutdown deadline"]]);
        } finally {
            lines.mockRestore();
            pool.mockRestore();
            run.mockRestore();
            register.mockRestore();
            setBootQuietPeriodForTests(null);
            jest.useRealTimers();
        }
    });

    test("normal disposal interrupts hidden runs before joining subscription workers", async () => {
        mockConfig({ disable: false });
        const host = fakeHost(projectDirectory());
        const effects: string[] = [];
        let subscribed = 0;
        host.event.subscribe = async function* ({ signal }) {
            const name = subscribed++ === 0 ? "dream" : "usage";
            const done = Promise.withResolvers<void>();
            signal.addEventListener(
                "abort",
                () => {
                    effects.push(`${name} abort`);
                    done.resolve();
                },
                { once: true },
            );
            await done.promise;
            effects.push(`${name} join`);
        };
        const create = hiddenCompletion.createV2HiddenCompletionExecutor;
        const hidden = spyOn(
            hiddenCompletion,
            "createV2HiddenCompletionExecutor",
        ).mockImplementation(async (...args) => {
            const executor = await create(...args);
            const dispose = executor.dispose;
            executor.dispose = async () => {
                effects.push("hidden interrupt and drain");
                await dispose();
            };
            return executor;
        });
        const clear = globalThis.clearInterval;
        const timer = spyOn(globalThis, "clearInterval").mockImplementation((id) => {
            effects.push("interval clear");
            clear(id);
        });
        const close = V2StoreReaderPool.prototype.closeWhenIdle;
        const pool = spyOn(V2StoreReaderPool.prototype, "closeWhenIdle").mockImplementation(
            function (this: V2StoreReaderPool, ms) {
                effects.push("pool close");
                return close.call(this, ms);
            },
        );
        try {
            const duties = await registerContext(host);
            await duties?.dispose();
            expect(effects).toEqual([
                "interval clear",
                "usage abort",
                "hidden interrupt and drain",
                "usage join",
                "dream abort",
                "dream join",
                "interval clear",
                "pool close",
            ]);
        } finally {
            pool.mockRestore();
            timer.mockRestore();
            hidden.mockRestore();
        }
    });

    for (const early of [false, true]) {
        test(
            early
                ? "early hook rejection disposes only resources setup reached"
                : "command registration rejection releases startup timers and subscription workers",
            async () => {
                mockConfig({ disable: false });
                setBootQuietPeriodForTests(Date.now());
                disposers.push(async () => setBootQuietPeriodForTests(null));
                const host = fakeHost(projectDirectory());
                const subscriptions = new Set<AbortSignal>();
                const endStreams = Promise.withResolvers<void>();
                host.event.subscribe = async function* ({ signal }) {
                    const ended = Promise.withResolvers<void>();
                    const abort = () => ended.resolve();
                    subscriptions.add(signal);
                    signal.addEventListener("abort", abort, { once: true });
                    try {
                        await Promise.race([ended.promise, endStreams.promise]);
                    } finally {
                        signal.removeEventListener("abort", abort);
                        subscriptions.delete(signal);
                    }
                };
                const intervals = new Set<ReturnType<typeof setInterval>>();
                const start = globalThis.setInterval;
                const clear = globalThis.clearInterval;
                const startSpy = spyOn(globalThis, "setInterval").mockImplementation((...args) => {
                    const id = start(...args);
                    intervals.add(id);
                    return id;
                });
                const clearSpy = spyOn(globalThis, "clearInterval").mockImplementation((id) => {
                    if (id !== undefined) intervals.delete(id as ReturnType<typeof setInterval>);
                    clear(id);
                });
                const bootQuietTimers = new Set<ReturnType<typeof setTimeout>>();
                const schedule = globalThis.setTimeout;
                const cancel = globalThis.clearTimeout;
                const scheduleSpy = spyOn(globalThis, "setTimeout").mockImplementation(
                    (...args) => {
                        const id = schedule(...args);
                        if ((args[1] ?? 0) >= BOOT_QUIET_MS / 2 && (args[1] ?? 0) <= BOOT_QUIET_MS)
                            bootQuietTimers.add(id);
                        return id;
                    },
                );
                const cancelSpy = spyOn(globalThis, "clearTimeout").mockImplementation((id) => {
                    if (id !== undefined)
                        bootQuietTimers.delete(id as ReturnType<typeof setTimeout>);
                    cancel(id);
                });
                const handles = () => ({
                    intervals: intervals.size,
                    bootQuietTimers: bootQuietTimers.size,
                    subscriptions: subscriptions.size,
                    scheduledProjects: _getDreamTimerStateForTests().directories.length,
                });
                const before = handles();
                let atFailure: ReturnType<typeof handles> | undefined;
                const failure = new Error("injected command registration failure");
                if (early) {
                    host.session.hook = async (stage) => {
                        if (stage !== "http.response") return;
                        atFailure = handles();
                        throw failure;
                    };
                }
                const register = spyOn(commands, "registerV2Commands").mockImplementation(
                    async () => {
                        atFailure = handles();
                        throw failure;
                    },
                );
                try {
                    await expect(registerContext(host)).rejects.toBe(failure);
                    expect(atFailure).toEqual(
                        early
                            ? {
                                  intervals: 1,
                                  bootQuietTimers: 0,
                                  subscriptions: 0,
                                  scheduledProjects: 0,
                              }
                            : {
                                  intervals: 2,
                                  bootQuietTimers: 2,
                                  subscriptions: 2,
                                  scheduledProjects: 1,
                              },
                    );
                    if (early) expect(register).not.toHaveBeenCalled();
                    expect(handles()).toEqual(before);
                } finally {
                    endStreams.resolve();
                    for (const id of intervals) clear(id);
                    for (const id of bootQuietTimers) cancel(id);
                    cancelSpy.mockRestore();
                    scheduleSpy.mockRestore();
                    register.mockRestore();
                    clearSpy.mockRestore();
                    startSpy.mockRestore();
                }
            },
        );
    }

    test("setup registers the project with the schedule timer and its cleanup unregisters it", async () => {
        mockConfig({ disable: false });
        const directory = projectDirectory();
        expect(_getDreamTimerStateForTests()).toEqual({ active: false, directories: [] });

        const dispose = await setup(fakeHost(directory));
        expect(_getDreamTimerStateForTests()).toEqual({ active: true, directories: [directory] });

        await dispose();
        expect(_getDreamTimerStateForTests()).toEqual({ active: false, directories: [] });
    });

    test("a disabled dreamer still registers independent maintenance", async () => {
        mockConfig({ disable: true });
        const directory = projectDirectory();
        const dispose = await setup(fakeHost(directory));
        disposers.unshift(dispose);
        expect(_getDreamTimerStateForTests()).toEqual({ active: true, directories: [directory] });
    });

    for (const [dreamerDisabled, bootGitEnabled] of [
        [true, true],
        [false, true],
        [true, false],
    ]) {
        const name = bootGitEnabled
            ? `git sweep indexes commits exactly once with dreamer ${dreamerDisabled ? "disabled" : "enabled"}`
            : "live git indexing starts after boot with dreamer disabled and embeddings off";
        test(name, async () => {
            const config = mockConfig({ disable: dreamerDisabled }, bootGitEnabled);
            const directory = projectDirectory();
            const commitMessage = `independent commit indexing ${directory}`;
            const env = isolatedTestGitEnv();
            for (const args of [
                ["init", "--quiet"],
                [
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.invalid",
                    "commit",
                    "--quiet",
                    "--allow-empty",
                    "-m",
                    commitMessage,
                ],
            ]) {
                const result = Bun.spawnSync(["git", "-C", directory, ...args], {
                    env,
                    windowsHide: true,
                });
                if (result.exitCode !== 0) throw new Error(result.stderr.toString());
            }
            setBootQuietPeriodForTests(0);
            const restoreStages = _setDreamTimerStagesForTests({
                runMessageHistoryMaintenance: async () => {},
            });
            disposers.push(async () => restoreStages());
            const logs = spyOn(logger, "log");
            disposers.push(async () => logs.mockRestore());
            const duties = await registerContext(fakeHost(directory));
            config.memory.git_commit_indexing.enabled = true;
            disposers.unshift(async () => {
                await duties?.dispose();
            });
            const db = openDatabase()!;
            const deadline = Date.now() + 10000;
            let count = 0;
            while (Date.now() < deadline) {
                count = (
                    db
                        .prepare("SELECT count(*) AS n FROM git_commits WHERE message = ?")
                        .get(commitMessage) as { n: number }
                ).n;
                if (count > 0) break;
                await new Promise((resolve) => setTimeout(resolve, 20));
            }
            expect(count, logs.mock.calls.map((args) => args.join(" ")).join("\n")).toBe(1);
            expect(
                logs.mock.calls.filter(([line]) =>
                    String(line).includes("[git-commits] sweep starting"),
                ).length,
            ).toBe(1);
            expect(_getDreamTimerStateForTests()).toEqual({
                active: true,
                directories: [directory],
            });
        }, 15000);
    }

    test("several contexts share one timer, and each cleanup removes only its own project", async () => {
        mockConfig({ disable: false });
        const first = projectDirectory();
        const second = projectDirectory();
        const intervals = spyOn(globalThis, "setInterval");
        disposers.push(async () => intervals.mockRestore());

        const firstContext = await registerContext(fakeHost(first));
        const secondContext = await registerContext(fakeHost(second));
        // Two projects on the timer, but only one interval in the process.
        expect(_getDreamTimerStateForTests()).toEqual({
            active: true,
            directories: [first, second],
        });
        const dreamTimerIntervals = intervals.mock.calls.filter(
            ([, ms]) => ms === 15 * 60 * 1000,
        ).length;
        expect(dreamTimerIntervals).toBe(1);

        await firstContext?.dispose();
        expect(_getDreamTimerStateForTests()).toEqual({ active: true, directories: [second] });

        await secondContext?.dispose();
        expect(_getDreamTimerStateForTests()).toEqual({ active: false, directories: [] });
    });

    test("a location rebuilt in place keeps the replacement's registration when the old one is disposed", async () => {
        mockConfig({ disable: false });
        const directory = projectDirectory();

        const previous = await registerContext(fakeHost(directory));
        const replacement = await registerContext(fakeHost(directory));
        expect(_getDreamTimerStateForTests()).toEqual({ active: true, directories: [directory] });

        // The old location's cleanup runs after its replacement registered.
        await previous?.dispose();
        expect(_getDreamTimerStateForTests()).toEqual({ active: true, directories: [directory] });

        await replacement?.dispose();
        expect(_getDreamTimerStateForTests()).toEqual({ active: false, directories: [] });
    });
});

/** The OpenCode 2 session table, as far as the parent lookup reads it. */
function createV2Store(
    rows: Array<{
        id: string;
        directory: string;
        parent_id?: string;
        metadata?: string;
        time_updated: number;
        time_archived?: number;
    }>,
): string {
    const dir = projectDirectory();
    const path = join(dir, "opencode.db");
    const db = new Database(path);
    db.exec(`CREATE TABLE session_v2 (id TEXT PRIMARY KEY, directory TEXT NOT NULL,
            parent_id TEXT, metadata TEXT, time_updated INTEGER NOT NULL, time_archived INTEGER);
        CREATE TABLE session_message (id TEXT PRIMARY KEY, session_id TEXT NOT NULL);`);
    const insert = db.prepare(
        "INSERT INTO session_v2 (id, directory, parent_id, metadata, time_updated, time_archived) VALUES (?, ?, ?, ?, ?, ?)",
    );
    // One transaction: 1,200 autocommit inserts each sync the file, which took
    // most of a 30 s test limit on a slow CI disk.
    db.exec("BEGIN");
    for (const row of rows)
        insert.run(
            row.id,
            row.directory,
            row.parent_id ?? null,
            row.metadata ?? null,
            row.time_updated,
            row.time_archived ?? null,
        );
    db.exec("COMMIT");
    db.close();
    return path;
}

describe("OpenCode 2 timer parent lookup", () => {
    test("picks the latest top-level user session in this directory only", () => {
        const path = createV2Store([
            { id: "ses-old", directory: "/work/app", time_updated: 1 },
            { id: "ses-latest", directory: "/work/app", time_updated: 5 },
            { id: "ses-child", directory: "/work/app", parent_id: "ses-old", time_updated: 9 },
            {
                id: "ses-hidden",
                directory: "/work/app",
                metadata: JSON.stringify({ magic_context: "hidden-run", role: "dreamer" }),
                time_updated: 9,
            },
            {
                id: "ses-holder",
                directory: "/work/app",
                metadata: JSON.stringify({ magic_context: "background-holder" }),
                time_updated: 10,
            },
            { id: "ses-archived", directory: "/work/app", time_updated: 9, time_archived: 9 },
            { id: "ses-sibling", directory: "/work/app-worktree", time_updated: 9 },
        ]);
        expect(findV2DreamParentSession(() => new V2StoreReader(path), "/work/app")).toBe(
            "ses-latest",
        );
    });

    test("finds nothing in a directory without a user session, and nothing when the store cannot be read", () => {
        const path = createV2Store([
            { id: "ses-sibling", directory: "/work/app-worktree", time_updated: 9 },
        ]);
        expect(
            findV2DreamParentSession(() => new V2StoreReader(path), "/work/app"),
        ).toBeUndefined();
        expect(
            findV2DreamParentSession(() => {
                throw new Error("store missing");
            }, "/work/app"),
        ).toBeUndefined();
    });

    // Issue 669: OpenCode 2 on Windows stores a session's directory with forward
    // slashes while the plugin's location uses backslashes. An exact comparison
    // found no parent, logged "no OpenCode 2 session in <dir> to parent a
    // timer-started dream run", and every task needing a child was skipped.
    test("finds the reporter's Windows session stored with forward slashes from a backslash location", () => {
        const path = createV2Store([
            {
                id: "ses_003d66de0ffehWx8sGUHOvz6wx",
                directory: "D:/coding/siac/wt/migracion-asincrona",
                time_updated: 5,
            },
            {
                id: "ses_f25830a8bffeSKtIB5Ja0MVb1v",
                directory: "D:/coding/siac/wt/migracion-asincrona",
                parent_id: "ses_003d66de0ffehWx8sGUHOvz6wx",
                time_updated: 9,
            },
            {
                id: "ses_f2b9cb3bcffewuQTM25cxU0TH1",
                directory: "D:/coding/siac/wt/notificaciones-pui",
                time_updated: 9,
            },
        ]);
        const logged: string[] = [];
        const logSpy = spyOn(logger, "log").mockImplementation((...args: unknown[]) => {
            logged.push(args.map(String).join(" "));
        });
        try {
            expect(
                findV2DreamParentSession(
                    () => new V2StoreReader(path),
                    "D:\\coding\\siac\\wt\\migracion-asincrona",
                ),
            ).toBe("ses_003d66de0ffehWx8sGUHOvz6wx");
        } finally {
            logSpy.mockRestore();
        }
        expect(
            logged.filter((line) => line.includes("to parent a timer-started dream run")),
        ).toEqual([]);
    });

    for (const [label, location] of [
        ["forward slashes against backslashes", "C:\\Users\\dev\\work\\app"],
        ["drive-letter case", "c:/Users/dev/work/app"],
        ["a trailing slash", "C:/Users/dev/work/app/"],
        ["a trailing backslash", "C:\\Users\\dev\\work\\app\\"],
        ["a `.` and a `..` segment", "C:\\Users\\dev\\.\\work\\tmp\\..\\app"],
    ] as const) {
        test(`a Windows location spelled with ${label} finds its own session`, () => {
            const path = createV2Store([
                { id: "ses-own", directory: "C:/Users/dev/work/app", time_updated: 1 },
                { id: "ses-other", directory: "C:/Users/dev/work/app-worktree", time_updated: 9 },
            ]);
            expect(findV2DreamParentSession(() => new V2StoreReader(path), location)).toBe(
                "ses-own",
            );
        });
    }

    test("a genuinely different Windows directory is still refused", () => {
        const path = createV2Store([
            { id: "ses-sibling", directory: "C:/Users/dev/work/app-worktree", time_updated: 9 },
            { id: "ses-parent-dir", directory: "C:/Users/dev/work", time_updated: 9 },
            { id: "ses-other-drive", directory: "D:/Users/dev/work/app", time_updated: 9 },
        ]);
        expect(
            findV2DreamParentSession(() => new V2StoreReader(path), "C:\\Users\\dev\\work\\app"),
        ).toBeUndefined();
    });

    test("the newest matching root wins even when it is past the first page of roots", () => {
        const rows = Array.from({ length: 1200 }, (_, index) => ({
            id: `ses-other-${String(index).padStart(4, "0")}`,
            directory: "/work/other",
            time_updated: 10_000 + index,
        }));
        const path = createV2Store([
            ...rows,
            { id: "ses-own-old", directory: "/work/app", time_updated: 1 },
            { id: "ses-own-new", directory: "/work/app/", time_updated: 2 },
        ]);
        expect(findV2DreamParentSession(() => new V2StoreReader(path), "/work/app")).toBe(
            "ses-own-new",
        );
    });
});
