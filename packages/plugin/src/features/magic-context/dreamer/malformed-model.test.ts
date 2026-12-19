/// <reference types="bun-types" />

import { afterEach, describe, expect, mock, test } from "bun:test";
import { MagicContextConfigSchema } from "../../../config/schema/magic-context";
import { Database } from "../../../shared/sqlite";
import { closeQuietly } from "../../../shared/sqlite-helpers";
import { insertMemory } from "../memory";
import { runMigrations } from "../migrations";
import { initializeDatabase } from "../storage-db";
import { acquireLease } from "./lease";
import { getDreamRuns } from "./storage-dream-runs";
import { getTaskScheduleState, seedTaskScheduleState } from "./storage-task-schedule";
import { buildDreamTaskRuntimeConfigs } from "./task-config";
import { createDreamTaskExecutor } from "./task-executor";
import { leaseKeyFor } from "./task-registry";
import { runDueTasksForProject, runManualDream } from "./task-scheduler";

/**
 * A dreamer model setting without a provider (`"gpt-5"`, `"/gpt-5"`,
 * `"openai/"`) used to be dropped silently: the task then ran on a fallback or
 * on the session's model. The task must instead be skipped with a recorded
 * reason that names the config key, and no model may be dispatched.
 */

let db: Database | null = null;

afterEach(() => {
    if (db) closeQuietly(db);
    db = null;
});

function freshDb(): Database {
    const database = new Database(":memory:");
    initializeDatabase(database);
    runMigrations(database);
    return database;
}

function curateConfig(opencode: Record<string, unknown>) {
    const dreamer = MagicContextConfigSchema.parse({ dreamer: { opencode } }).dreamer;
    const curate = buildDreamTaskRuntimeConfigs(dreamer, "opencode").find(
        (task) => task.task === "curate",
    );
    if (!curate) throw new Error("curate task missing");
    return { ...curate, schedule: "0 3 * * *", timeoutMinutes: 5 };
}

/** An OpenCode 2 carrier that records every child it is asked to open. */
function carrier() {
    const open = mock(async (_identity: { model?: unknown; configuredModels?: unknown }) => {
        throw new Error("stop after open");
    });
    return {
        open,
        executor: {
            capabilities: { tools: true, harness: "opencode2" as const },
            open,
            async attempt(): Promise<never> {
                throw new Error("unexpected prompt");
            },
            async collect(): Promise<never> {
                throw new Error("unexpected read");
            },
            async close() {},
        },
    };
}

/**
 * An OpenCode 1 / Pi facade client that records every session call, the only
 * surface that creates a child or prompts a model.
 */
function recordingClient() {
    const calls: string[] = [];
    const session = new Proxy(
        {},
        {
            get: (_target, key) =>
                key === "then"
                    ? undefined
                    : () => {
                          calls.push(`session.${String(key)}`);
                          throw new Error(`unexpected session.${String(key)}`);
                      },
        },
    );
    return { calls, client: { session } };
}

const MALFORMED = ["gpt-5", "/gpt-5", "openai/", " openai /  ", "@dreamer"];

describe("a dreamer task whose effective primary model lacks a provider", () => {
    for (const model of MALFORMED) {
        test(`is skipped on the timer without opening a child (${JSON.stringify(model)})`, async () => {
            db = freshDb();
            const project = "/repo/malformed-timer";
            insertMemory(db, {
                projectPath: project,
                category: "ARCHITECTURE",
                content: "A fact.",
            });
            const host = carrier();
            const config = curateConfig({ model, fallback_models: ["provider/fallback"] });
            const executor = createDreamTaskExecutor({
                sessionDirectory: project,
                openOpenCodeDb: () => null,
                hiddenCompletionExecutor: host.executor as never,
                findParentSessionId: async () => "ses-parent",
            });
            const now = Date.now();
            seedTaskScheduleState(db, project, "curate", now - 1000, null, config.schedule);

            await runDueTasksForProject({
                db,
                projectIdentity: project,
                tasks: [config],
                executor,
                now,
            });

            expect(host.open).not.toHaveBeenCalled();
            const run = JSON.parse(getDreamRuns(db, project)[0]!.tasks_json)[0];
            expect(run.status).toBe("skipped");
            expect(run.skipReason).toBe(
                'dreamer.opencode.model is not a "provider/model" reference: write it as a provider id, a slash, then the model id; the task does not run until it is fixed',
            );
            const state = getTaskScheduleState(db, project, "curate")!;
            expect(state.lastStatus).toBe("skipped");
            expect(state.retryCount).toBe(0);
            expect(state.nextDueAt).toBeGreaterThan(now);
            // The lease is released: another holder can take it at once.
            expect(acquireLease(db, "other", leaseKeyFor("curate", project))).toBe(true);
        });
    }

    test("a malformed task override is skipped even though the harness default is valid", async () => {
        db = freshDb();
        const project = "/repo/malformed-manual";
        insertMemory(db, { projectPath: project, category: "ARCHITECTURE", content: "A fact." });
        const { calls, client } = recordingClient();
        const config = curateConfig({
            model: "provider/default",
            tasks: { curate: { model: "gpt-5", fallback_models: ["provider/fallback"] } },
        });

        const summary = await runManualDream({
            db,
            projectIdentity: project,
            task: "curate",
            tasks: [config],
            executor: createDreamTaskExecutor({
                client: client as never,
                parentSessionId: "ses-parent",
                sessionDirectory: project,
                openOpenCodeDb: () => null,
            }),
        });

        expect(calls).toEqual([]);
        expect(summary.ran).toEqual([]);
        expect(summary.failed).toEqual([]);
        const reason = JSON.parse(getDreamRuns(db, project)[0]!.tasks_json)[0].skipReason;
        expect(reason).toContain("dreamer.opencode.tasks.curate.model");
        expect(reason).not.toContain("gpt-5");
    });

    test("a valid task override still runs when only the harness default is malformed", async () => {
        db = freshDb();
        const project = "/repo/valid-override";
        insertMemory(db, { projectPath: project, category: "ARCHITECTURE", content: "A fact." });
        const host = carrier();
        const config = curateConfig({
            model: "gpt-5",
            tasks: { curate: { model: "provider/override" } },
        });
        const leaseKey = leaseKeyFor("curate", project);
        expect(acquireLease(db, "holder", leaseKey)).toBe(true);

        await createDreamTaskExecutor({
            sessionDirectory: project,
            openOpenCodeDb: () => null,
            hiddenCompletionExecutor: host.executor as never,
            findParentSessionId: async () => "ses-parent",
        })(config, { db, projectIdentity: project, holderId: "holder", leaseKey });

        expect(host.open).toHaveBeenCalled();
        expect(host.open.mock.calls[0]?.[0].model).toMatchObject({ model: "provider/override" });
    });

    test("valid and intentionally omitted models still reach the model", async () => {
        for (const opencode of [{ model: "provider/model/with/slashes" }, {}]) {
            db = freshDb();
            const project = "/repo/valid-default";
            insertMemory(db, {
                projectPath: project,
                category: "ARCHITECTURE",
                content: "A fact.",
            });
            const host = carrier();
            const leaseKey = leaseKeyFor("curate", project);
            expect(acquireLease(db, "holder", leaseKey)).toBe(true);

            await createDreamTaskExecutor({
                sessionDirectory: project,
                openOpenCodeDb: () => null,
                hiddenCompletionExecutor: host.executor as never,
                findParentSessionId: async () => "ses-parent",
            })(curateConfig(opencode), {
                db,
                projectIdentity: project,
                holderId: "holder",
                leaseKey,
            });

            expect(host.open).toHaveBeenCalled();
            closeQuietly(db);
            db = null;
        }
    });
});
