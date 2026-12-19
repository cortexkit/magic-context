import { afterEach, describe, expect, test } from "bun:test";
import { DreamerConfigSchema } from "@magic-context/core/config/schema/magic-context";
import { getDreamRuns } from "@magic-context/core/features/magic-context/dreamer/storage-dream-runs";
import { buildDreamTaskRuntimeConfigs } from "@magic-context/core/features/magic-context/dreamer/task-config";
import { createDreamTaskExecutor } from "@magic-context/core/features/magic-context/dreamer/task-executor";
import { runManualDream } from "@magic-context/core/features/magic-context/dreamer/task-scheduler";
import { insertMemory } from "@magic-context/core/features/magic-context/memory";
import { runMigrations } from "@magic-context/core/features/magic-context/migrations";
import { initializeDatabase } from "@magic-context/core/features/magic-context/storage-db";
import { Database } from "@magic-context/core/shared/sqlite";
import { validatePiDreamerModels } from "./index";

/**
 * Pi's registry validation drops a model it cannot find and promotes the
 * next entry. A primary without a provider must not be promoted past: the
 * task stays marked and the shared executor skips it.
 */

let db: Database | undefined;

afterEach(() => {
	db?.close();
	db = undefined;
});

const registry = {
	find: (provider: string, model: string) =>
		provider === "mock" && model === "known" ? {} : undefined,
};

function curate(dreamer: Record<string, unknown>, harness: "pi" | "omp") {
	const tasks = buildDreamTaskRuntimeConfigs(
		DreamerConfigSchema.parse(dreamer),
		harness,
	);
	return validatePiDreamerModels(tasks, registry, harness).find(
		(task) => task.task === "curate",
	);
}

describe("Pi dreamer with a model setting that lacks a provider", () => {
	test("registry validation keeps the skip marker after promoting a fallback", async () => {
		const task = curate(
			{ pi: { model: "gpt-5", fallback_models: ["mock/known"] } },
			"pi",
		);
		if (!task) throw new Error("curate task missing");
		expect(task).toMatchObject({
			model: { model: "mock/known" },
			malformedModelConfigKey: "dreamer.pi.model",
		});

		db = new Database(":memory:");
		initializeDatabase(db);
		runMigrations(db);
		const project = "/repo/pi-malformed";
		insertMemory(db, {
			projectPath: project,
			category: "ARCHITECTURE",
			content: "A fact.",
		});
		// Only the session surface reaches a model; accounting hooks stay absent.
		const calls: string[] = [];
		const client = {
			session: new Proxy(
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
			),
		};
		const summary = await runManualDream({
			db,
			projectIdentity: project,
			task: "curate",
			tasks: [task],
			executor: createDreamTaskExecutor({
				client: client as never,
				sessionDirectory: project,
				openOpenCodeDb: () => null,
			}),
		});

		expect(calls).toEqual([]);
		expect(summary.ran).toEqual([]);
		expect(summary.failed).toEqual([]);
		const run = JSON.parse(getDreamRuns(db, project)[0]?.tasks_json ?? "[]")[0];
		expect(run.status).toBe("skipped");
		expect(run.skipReason).toContain("dreamer.pi.model");
	});

	test("an OMP role selector stays a valid primary on OMP only", () => {
		expect(
			curate({ omp: { model: "@dreamer" } }, "omp")?.malformedModelConfigKey,
		).toBeUndefined();
		expect(curate({ omp: { model: "@dreamer" } }, "omp")?.model).toMatchObject({
			model: "@dreamer",
		});
		expect(
			curate({ pi: { model: "@dreamer" } }, "pi")?.malformedModelConfigKey,
		).toBe("dreamer.pi.model");
	});
});
