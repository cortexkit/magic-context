import { afterEach, describe, expect, spyOn, test } from "bun:test";
import { mkdirSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import * as configLoader from "../../config";
import { cortexKitProjectConfigBasePath } from "../../config/migrate-config-location";
import { MagicContextConfigSchema } from "../../config/schema/magic-context";
import { getTaskScheduleState } from "../../features/magic-context/dreamer/storage-task-schedule";
import { resolveProjectIdentityForSession } from "../../features/magic-context/memory/project-identity";
import { closeDatabase, openDatabase } from "../../features/magic-context/storage";
import { resetCtxReduceRegisteredGloballyForTest } from "../../hooks/magic-context/ctx-reduce-availability";
import { _resetDreamTimerForTests } from "../../plugin/dream-timer";
import { _resetHarnessForTesting } from "../../shared/harness";
import { detectConfigFile } from "../../shared/jsonc-parser";
import * as notifications from "../../shared/rpc-notifications";
import { Database, type Statement } from "../../shared/sqlite";
import { cleanupTestTempDir, createTestTempDir } from "../../shared/test-temp-dir";
import { V2StoreReader } from "../store-reader";
import { registerContext } from "./context";
import * as dreamManual from "./dream-manual";
import * as storageGate from "./storage-gate";
import type { V2CommandInvocation, V2Context } from "./types";

/**
 * `/ctx-dream` on OpenCode 2 must run with the configuration the user has now,
 * not the one the plugin started with. The dreamer's model, variant and
 * fallback models are live settings: the scheduled runs re-read them before
 * every run, and the manual run has to read the same live sample.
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
    const { dir } = createTestTempDir("mc-v2-dream-manual-live-");
    directories.push(dir);
    return dir;
}

interface RegisteredCommand {
    name: string;
    execute: (input: V2CommandInvocation) => Promise<void>;
}

function fakeHost(directory: string, commands: RegisteredCommand[]): V2Context {
    return {
        location: { directory },
        agent: { transform: async () => {}, reload: async () => {} },
        model: { list: () => [] },
        storage: { get: async () => undefined, set: async () => {} },
        event: { subscribe: async function* () {} },
        tool: { hook: async () => {} },
        command: {
            async transform(callback: (editor: { add: (c: RegisteredCommand) => void }) => void) {
                callback({ add: (definition) => commands.push(definition) });
                return {};
            },
            async reload() {},
        },
        session: {
            remove: async () => {},
            compact: async () => {},
            interrupt: async () => ({ interrupted: true }),
            hook: async () => {},
            get: async () => ({ location: { directory } }),
        },
    } as unknown as V2Context;
}

function dreamerConfig(dreamer: Record<string, unknown>, memoryEnabled = false) {
    return MagicContextConfigSchema.parse({
        auto_update: false,
        historian: { disable: true },
        dreamer,
        memory: { enabled: memoryEnabled, git_commit_indexing: { enabled: false } },
        embedding: { provider: "off" },
    });
}

/**
 * Boot with `boot`, then change the configuration the loader returns to `next`
 * and touch the project config file, which is what makes the live reader load
 * again (it reloads only when one of the config files changed on disk).
 */
async function bootThenReload(
    directory: string,
    boot: ReturnType<typeof dreamerConfig>,
    next: ReturnType<typeof dreamerConfig>,
    run?: typeof dreamManual.runManualDreamNow,
) {
    let current = boot;
    const detailed = configLoader.loadPluginConfigDetailed(directory, false);
    const load = spyOn(configLoader, "loadPluginConfigDetailed").mockImplementation(() => ({
        ...detailed,
        config: current,
    }));
    const db = openDatabase();
    if (!db) throw new Error("throwaway test store unavailable");
    // The storage gate opens the throwaway test store, so both the boot probe and
    // the dream handler's `storage.require()` find it.
    const createGate = storageGate.createV2StorageGate;
    const gate = spyOn(storageGate, "createV2StorageGate").mockImplementation((options) =>
        createGate({ ...options, open: () => db }),
    );
    const runs: Array<Parameters<typeof dreamManual.runManualDreamNow>[0]> = [];
    const outcomes: Array<ReturnType<typeof dreamManual.runManualDreamNow>> = [];
    const manual = spyOn(dreamManual, "runManualDreamNow").mockImplementation(async (args) => {
        runs.push(args);
        if (run) {
            const outcome = run(args);
            outcomes.push(outcome);
            return outcome;
        }
        return {
            summary: {
                ran: [],
                skippedNoWork: [],
                deferredBusy: [],
                failed: [],
                backlogBefore: {},
                backlogAfter: {},
            },
            unsupportedTasks: [],
        };
    });
    disposers.push(async () => {
        load.mockRestore();
        gate.mockRestore();
        manual.mockRestore();
    });

    const commands: RegisteredCommand[] = [];
    const duties = await registerContext(fakeHost(directory, commands));
    const dispose = async () => {
        await duties?.dispose();
    };
    disposers.unshift(dispose);

    current = next;
    const projectConfig = detectConfigFile(cortexKitProjectConfigBasePath(directory)).path;
    mkdirSync(dirname(projectConfig), { recursive: true });
    writeFileSync(projectConfig, "{}\n");

    const dream = commands.find((command) => command.name === "ctx-dream");
    if (!dream) throw new Error("ctx-dream was not registered");
    return { db, dispose, dream, outcomes, runs };
}

for (const boundary of ["root", "oldest-message", "message"] as const) {
    test(`manual retrospective stops after the first ${boundary} SQL page on shutdown`, () =>
        shutdownAfterPage(boundary));
}

async function shutdownAfterPage(boundary: "root" | "oldest-message" | "message") {
    const directory = projectDirectory();
    const path = join(directory, "opencode.db");
    const host = new Database(path);
    host.exec(`CREATE TABLE session_v2(id TEXT PRIMARY KEY, parent_id TEXT, metadata TEXT);
        CREATE TABLE session_message(id TEXT PRIMARY KEY, session_id TEXT, type TEXT, seq INTEGER, time_created INTEGER, data TEXT);
        WITH RECURSIVE ids(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM ids WHERE i<501)
        INSERT INTO session_v2 SELECT printf('root-%03d', i), NULL, '{}' FROM ids`);
    if (boundary !== "root") {
        host.prepare(`INSERT INTO session_message
            SELECT id || '-first', id, 'user', 1, ?, '{"text":"First turn"}' FROM session_v2`).run(
            Date.now(),
        );
    }
    host.close();
    const oldPath = process.env.OPENCODE_DB;
    process.env.OPENCODE_DB = path;
    disposers.push(async () => {
        if (oldPath === undefined) delete process.env.OPENCODE_DB;
        else process.env.OPENCODE_DB = oldPath;
    });
    const project = resolveProjectIdentityForSession(directory);
    if (!project) throw new Error("test directory has no project identity");
    const config = dreamerConfig({ opencode: { model: "provider/model" } }, true);
    const f = await bootThenReload(directory, config, config, dreamManual.runManualDreamNow);
    f.db
        .prepare(`WITH RECURSIVE ids(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM ids WHERE i<501)
         INSERT OR REPLACE INTO session_projects (session_id, harness, project_path, updated_at)
         SELECT printf('root-%03d', i), 'opencode2', ?, 0 FROM ids`)
        .run(project);

    const pages: number[] = [];
    let stopAtFirstPage = boundary !== "root";
    const queuedShutdown = Promise.withResolvers<void>();
    let shutdown: Promise<void> | undefined;
    const query = {
        root: "SELECT MAX(time_created) FROM session_message",
        "oldest-message": "MIN(time_created) AS time FROM session_message",
        message: "WITH users AS (",
    }[boundary];
    const prototype = V2StoreReader.prototype as unknown as { prepare(sql: string): Statement };
    const prepare = prototype.prepare;
    const statements = spyOn(prototype, "prepare").mockImplementation(function (
        this: V2StoreReader,
        sql,
    ) {
        const statement = prepare.call(this, sql);
        if (!sql.includes(query)) return statement;
        return {
            ...statement,
            all(...ids: unknown[]) {
                const rows = statement.all(...ids);
                pages.push(
                    boundary === "message" ? 1 : ids.length - Number(boundary === "oldest-message"),
                );
                if (stopAtFirstPage && pages.length === 1) {
                    setImmediate(() => {
                        shutdown = f.dispose();
                        queuedShutdown.resolve();
                    });
                }
                return rows;
            },
        };
    });
    const notice = spyOn(notifications, "pushNotification");
    const invocation = {
        sessionID: "ses_manual",
        prompt: { text: "retrospective" },
        delivery: "steer",
    } as const;
    try {
        if (boundary === "root") {
            await f.dream.execute(invocation);
            expect((await f.outcomes[0])?.summary.failed).toEqual([]);
            expect(pages).toEqual([500, 1]);
            await new Promise<void>((resolve) => setImmediate(resolve));
        }
        const previous = getTaskScheduleState(f.db, project, "retrospective");
        const runs = () =>
            f.db
                .prepare("SELECT id, tasks_failed FROM dream_runs WHERE project_path = ?")
                .all(project);
        const previousRuns = runs();
        expect(previousRuns).toHaveLength(boundary === "root" ? 1 : 0);
        notice.mockClear();
        pages.length = 0;
        stopAtFirstPage = true;

        await f.dream.execute(invocation);
        const outcome = await f.outcomes.at(-1);
        expect(pages.length).toBeGreaterThan(0);
        await queuedShutdown.promise;
        await shutdown;
        await new Promise<void>((resolve) => setImmediate(resolve));
        expect(pages).toEqual([boundary === "message" ? 1 : 500]);
        expect(outcome?.summary.failed).toEqual([]);
        expect(getTaskScheduleState(f.db, project, "retrospective")).toEqual(previous);
        expect(runs()).toEqual(previousRuns);
        expect(
            notice.mock.calls.filter(
                ([kind, payload, session]) =>
                    session === invocation.sessionID &&
                    (kind === "action" || payload.variant === "error"),
            ),
        ).toEqual([]);
    } finally {
        await shutdown;
        notice.mockRestore();
        statements.mockRestore();
    }
}

describe("OpenCode 2 manual /ctx-dream reads the live dreamer configuration", () => {
    test("a manual dream request after disposal is refused as a reload", async () => {
        const config = dreamerConfig({ opencode: { model: "provider/model" } });
        const { dispose, dream, runs } = await bootThenReload(projectDirectory(), config, config);
        await dispose();

        await expect(
            dream.execute({ sessionID: "ses_manual", prompt: { text: "" }, delivery: "steer" }),
        ).rejects.toThrow(/^Magic Context was reloading\. Run \/ctx-dream again\.$/);
        expect(runs).toHaveLength(0);
    });

    test("a model changed after startup is the model the manual run uses", async () => {
        const directory = projectDirectory();
        const { dream, runs } = await bootThenReload(
            directory,
            dreamerConfig({
                opencode: {
                    model: "claude-agent/haiku",
                    variant: "high",
                    fallback_models: ["old/fallback"],
                },
            }),
            dreamerConfig({
                opencode: {
                    model: "opencode/deepseek-v4.1-flash-free",
                    variant: "low",
                    fallback_models: ["new/fallback"],
                },
            }),
        );

        await dream.execute({ sessionID: "ses_manual", prompt: { text: "" }, delivery: "steer" });

        expect(runs).toHaveLength(1);
        expect(runs[0]?.dreamer.opencode).toEqual({
            model: "opencode/deepseek-v4.1-flash-free",
            variant: "low",
            fallback_models: ["new/fallback"],
        });
    });

    test("a dreamer disabled after startup refuses the manual run", async () => {
        const directory = projectDirectory();
        const { dream, runs } = await bootThenReload(
            directory,
            dreamerConfig({ opencode: { model: "provider/model" } }),
            dreamerConfig({ disable: true, opencode: { model: "provider/model" } }),
        );

        await expect(
            dream.execute({ sessionID: "ses_manual", prompt: { text: "" }, delivery: "steer" }),
        ).rejects.toThrow("dreamer unavailable");
        expect(runs).toHaveLength(0);
    });
});
