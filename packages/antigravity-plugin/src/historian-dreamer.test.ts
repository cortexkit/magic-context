import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { execFileSync } from "node:child_process";
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { parsePluginConfig } from "@magic-context/core/config";
import { getCompartments } from "@magic-context/core/features/magic-context/compartment-storage";
import { resolveProjectIdentity } from "@magic-context/core/features/magic-context/memory/project-identity";
import { getMemoriesByProject } from "@magic-context/core/features/magic-context/memory/storage-memory";
import {
	closeDatabase,
	openDatabaseAsync,
} from "@magic-context/core/features/magic-context/storage-db";
import type { Database } from "@magic-context/core/shared/sqlite";
import type {
	SubagentRunner,
	SubagentRunOptions,
	SubagentRunResult,
} from "@magic-context/core/shared/subagent-runner";
import { runAntigravityDreamTask } from "./dreamer-runner";
import { runAntigravityHistorian } from "./historian-worker";
import { shutdownAntigravityRuntime } from "./runtime";
import { parseAgyJsonOutput } from "./subagent-runner";

const ENV_KEYS = ["XDG_CONFIG_HOME", "XDG_DATA_HOME", "MAGIC_CONTEXT_TEST_DATA_DIR"] as const;

let tmpDir: string;
let repoDir: string;
let dbPath: string;
let db: Database;
let projectIdentity: string;
let savedEnv: Record<string, string | undefined>;

function writeTranscript(path: string): void {
	const lines = [
		{
			step_index: 0,
			type: "USER_INPUT",
			created_at: "2026-01-01T00:00:00.000Z",
			content: "<USER_REQUEST>Design the shared SQLite architecture</USER_REQUEST>",
		},
		{
			step_index: 1,
			type: "PLANNER_RESPONSE",
			created_at: "2026-01-01T00:00:05.000Z",
			model: "gemini-4-carbon-low",
			response: "We should use one shared SQLite database with FTS5 search.",
		},
		{
			step_index: 2,
			type: "USER_INPUT",
			created_at: "2026-01-01T00:00:10.000Z",
			content: "<USER_REQUEST>How should facts be promoted?</USER_REQUEST>",
		},
		{
			step_index: 3,
			type: "PLANNER_RESPONSE",
			created_at: "2026-01-01T00:00:15.000Z",
			model: "gemini-4-carbon-low",
			response: "Historian compartments promote durable facts into project memory.",
		},
	];
	writeFileSync(path, `${lines.map((line) => JSON.stringify(line)).join("\n")}\n`, "utf8");
}

function buildHistorianXml(args: {
	start: number;
	end: number;
	unprocessedFrom: number;
	includeFacts?: boolean;
}): string {
	const factsBlock =
		args.includeFacts === false
			? ""
			: `
<facts>
<ARCHITECTURE>
* [at_compartment=1] Project memory uses a shared SQLite database with FTS5 search.
</ARCHITECTURE>
</facts>`;
	return `<output>
<compartments>
<compartment start="${args.start}" end="${args.end}" title="Architecture planning" episode_type="planning" importance="60">
<p1>Discussed the SQLite architecture and planned the next steps.</p1>
<p2>SQLite architecture discussion and next steps.</p2>
<p3>SQLite architecture plan.</p3>
<p4>Architecture plan.</p4>
</compartment>
</compartments>${factsBlock}
<unprocessed_from>${args.unprocessedFrom}</unprocessed_from>
</output>`;
}

function createMockRunner(
	handler: (options: SubagentRunOptions, callIndex: number) => SubagentRunResult,
): { runner: SubagentRunner; calls: SubagentRunOptions[] } {
	const calls: SubagentRunOptions[] = [];
	const runner: SubagentRunner = {
		harness: "antigravity",
		async run(options) {
			const index = calls.length;
			calls.push(options);
			return handler(options, index);
		},
	};
	return { runner, calls };
}

function initTempGitRepo(dir: string): void {
	const gitEnv = {
		...process.env,
		GIT_CONFIG_NOSYSTEM: "1",
		GIT_CONFIG_GLOBAL: "/dev/null",
	};
	execFileSync("git", ["-c", "init.defaultBranch=main", "init", "-q"], { cwd: dir, env: gitEnv });
	execFileSync("git", ["config", "user.email", "test@example.com"], { cwd: dir, env: gitEnv });
	execFileSync("git", ["config", "user.name", "Magic Context Test"], { cwd: dir, env: gitEnv });
	writeFileSync(
		join(dir, "ARCHITECTURE.md"),
		"# Architecture\n\nShared SQLite database with FTS5 search.\n",
		"utf8",
	);
	execFileSync("git", ["add", "ARCHITECTURE.md"], { cwd: dir, env: gitEnv });
	execFileSync("git", ["-c", "commit.gpgsign=false", "commit", "-q", "-m", "init repo"], {
		cwd: dir,
		env: gitEnv,
	});
}

beforeEach(async () => {
	savedEnv = {};
	for (const key of ENV_KEYS) savedEnv[key] = process.env[key];
	tmpDir = mkdtempSync(join(tmpdir(), "mc-agy-test-"));
	const configHome = join(tmpDir, "xdg-config");
	const dataHome = join(tmpDir, "xdg-data");
	mkdirSync(configHome, { recursive: true });
	mkdirSync(dataHome, { recursive: true });
	process.env.XDG_CONFIG_HOME = configHome;
	process.env.XDG_DATA_HOME = dataHome;
	process.env.MAGIC_CONTEXT_TEST_DATA_DIR = dataHome;

	repoDir = join(tmpDir, "repo");
	dbPath = join(tmpDir, "context.db");
	mkdirSync(repoDir, { recursive: true });
	initTempGitRepo(repoDir);
	projectIdentity = resolveProjectIdentity(repoDir, true);

	const opened = await openDatabaseAsync({ dbPath });
	if (!opened) throw new Error("Expected isolated test database");
	db = opened;
});

afterEach(async () => {
	await shutdownAntigravityRuntime({ closeDb: true });
	await closeDatabase();
	for (const key of ENV_KEYS) {
		const value = savedEnv[key];
		if (value === undefined) delete process.env[key];
		else process.env[key] = value;
	}
	rmSync(tmpDir, { recursive: true, force: true });
});

describe("parseAgyJsonOutput", () => {
	test("parses clean JSON output", () => {
		const parsed = parseAgyJsonOutput(
			JSON.stringify({
				status: "SUCCESS",
				response: "Hello from agy",
				usage: { input_tokens: 12, output_tokens: 4 },
			}),
		);
		expect(parsed).toMatchObject({
			status: "SUCCESS",
			response: "Hello from agy",
			usage: { input_tokens: 12, output_tokens: 4 },
		});
	});

	test("parses noisy stdout with trailing JSON line", () => {
		const parsed = parseAgyJsonOutput(
			[
				"warning: cache cold",
				"{ malformed json line",
				JSON.stringify({ status: "SUCCESS", response: "final answer" }),
			].join("\n"),
		);
		expect(parsed?.response).toBe("final answer");
	});

	test("parses error payloads and returns null for non-JSON stdout", () => {
		const parsed = parseAgyJsonOutput(
			JSON.stringify({ status: "ERROR", error: "quota exceeded", finished_reason: "error" }),
		);
		expect(parsed).toMatchObject({
			status: "ERROR",
			error: "quota exceeded",
			finished_reason: "error",
		});
		expect(parseAgyJsonOutput("plain text without json\nstill nothing")).toBeNull();
	});
});

describe("runAntigravityHistorian", () => {
	test("persists compartments, promotes facts to memories, and records historian_runs with harness=antigravity", async () => {
		const transcriptPath = join(tmpDir, "transcript.jsonl");
		writeTranscript(transcriptPath);
		const config = parsePluginConfig({
			embedding: { provider: "off" },
			memory: { enabled: true },
			historian: { antigravity: { model: "gemini-4-carbon-low" } },
		});
		const sessionId = "agy-historian-session";
		const { runner, calls } = createMockRunner((options) => ({
			ok: true,
			assistantText: buildHistorianXml({ start: 1, end: 3, unprocessedFrom: 4 }),
			durationMs: 4,
			meta: { model: options.model },
		}));

		const result = await runAntigravityHistorian({
			db,
			sessionId,
			projectIdentity,
			projectDir: repoDir,
			transcriptPath,
			config,
			runner,
			keepTailMessages: 1,
			force: true,
		});

		expect(result).toEqual({
			ok: true,
			compartmentsAdded: 1,
			factsPromoted: 1,
			range: { start: 1, end: 3 },
		});
		expect(calls).toHaveLength(1);
		expect(calls[0]).toMatchObject({
			agent: "historian",
			model: "gemini-4-carbon-low",
			accountingSessionId: sessionId,
			accountingSubagent: "historian",
		});

		const compartments = getCompartments(db, sessionId);
		expect(compartments).toHaveLength(1);
		expect(compartments[0]).toMatchObject({
			startMessage: 1,
			endMessage: 3,
			title: "Architecture planning",
		});

		const memories = getMemoriesByProject(db, projectIdentity);
		expect(memories).toHaveLength(1);
		expect(memories[0]).toMatchObject({
			category: "ARCHITECTURE",
			status: "active",
		});
		expect(memories[0]?.content).toContain("shared SQLite database with FTS5 search");

		const runRow = db
			.prepare(
				"SELECT harness, status, run_kind, compartments_produced, facts_emitted FROM historian_runs WHERE session_id = ?",
			)
			.get(sessionId) as {
			harness: string;
			status: string;
			run_kind: string;
			compartments_produced: number;
			facts_emitted: number;
		};
		expect(runRow).toEqual({
			harness: "antigravity",
			status: "success",
			run_kind: "incremental",
			compartments_produced: 1,
			facts_emitted: 1,
		});
	});

	test("repairs invalid XML with one repair pass", async () => {
		const transcriptPath = join(tmpDir, "transcript.jsonl");
		writeTranscript(transcriptPath);
		const config = parsePluginConfig({
			embedding: { provider: "off" },
			memory: { enabled: true },
			historian: { antigravity: { model: "gemini-4-carbon-low" } },
		});
		const sessionId = "agy-historian-repair";
		const { runner, calls } = createMockRunner((_options, callIndex) => {
			if (callIndex === 0) {
				return {
					ok: true,
					assistantText: "<output><compartments></compartments></output>",
					durationMs: 3,
				};
			}
			return {
				ok: true,
				assistantText: buildHistorianXml({ start: 1, end: 3, unprocessedFrom: 4 }),
				durationMs: 3,
			};
		});

		const result = await runAntigravityHistorian({
			db,
			sessionId,
			projectIdentity,
			projectDir: repoDir,
			transcriptPath,
			config,
			runner,
			keepTailMessages: 1,
			force: true,
		});

		expect(result.ok).toBe(true);
		expect(result.compartmentsAdded).toBe(1);
		expect(result.factsPromoted).toBe(1);
		expect(calls).toHaveLength(2);
		expect(calls[1]?.userMessage).toContain("Your previous XML response was invalid");
		expect(getCompartments(db, sessionId)).toHaveLength(1);
	});

	test("returns ok=false when initial and repair XML are both invalid", async () => {
		const transcriptPath = join(tmpDir, "transcript.jsonl");
		writeTranscript(transcriptPath);
		const config = parsePluginConfig({
			embedding: { provider: "off" },
			historian: { antigravity: { model: "gemini-4-carbon-low" } },
		});
		const sessionId = "agy-historian-invalid";
		const { runner, calls } = createMockRunner(() => ({
			ok: true,
			assistantText: "not valid historian xml",
			durationMs: 2,
		}));

		const result = await runAntigravityHistorian({
			db,
			sessionId,
			projectIdentity,
			projectDir: repoDir,
			transcriptPath,
			config,
			runner,
			keepTailMessages: 1,
			force: true,
		});

		expect(result.ok).toBe(false);
		expect(result.compartmentsAdded).toBe(0);
		expect(result.reason).toContain("failed validation");
		expect(calls).toHaveLength(2);
		expect(getCompartments(db, sessionId)).toHaveLength(0);
	});

	test("extraction-free recomp records run_kind=recomp and promotes no facts", async () => {
		const transcriptPath = join(tmpDir, "transcript.jsonl");
		writeTranscript(transcriptPath);
		const config = parsePluginConfig({
			embedding: { provider: "off" },
			memory: { enabled: true },
			historian: { antigravity: { model: "gemini-4-carbon-low" } },
		});
		const sessionId = "agy-historian-recomp";
		const { runner } = createMockRunner(() => ({
			ok: true,
			assistantText: buildHistorianXml({
				start: 1,
				end: 3,
				unprocessedFrom: 4,
				includeFacts: false,
			}),
			durationMs: 2,
		}));

		const result = await runAntigravityHistorian({
			db,
			sessionId,
			projectIdentity,
			projectDir: repoDir,
			transcriptPath,
			config,
			runner,
			keepTailMessages: 1,
			force: true,
			extractionFree: true,
		});

		expect(result.ok).toBe(true);
		expect(result.compartmentsAdded).toBe(1);
		expect(result.factsPromoted).toBe(0);
		const runRow = db
			.prepare("SELECT harness, run_kind FROM historian_runs WHERE session_id = ?")
			.get(sessionId) as { harness: string; run_kind: string };
		expect(runRow).toEqual({ harness: "antigravity", run_kind: "recomp" });
	});

	test("returns skipped when historian.antigravity.model is not configured", async () => {
		const transcriptPath = join(tmpDir, "transcript.jsonl");
		writeTranscript(transcriptPath);
		const result = await runAntigravityHistorian({
			db,
			sessionId: "agy-historian-unconfigured",
			projectIdentity,
			projectDir: repoDir,
			transcriptPath,
			config: parsePluginConfig({}),
		});
		expect(result).toMatchObject({
			ok: false,
			skipped: true,
			compartmentsAdded: 0,
			factsPromoted: 0,
		});
		expect(result.reason).toContain("historian.antigravity.model");
	});
});

describe("runAntigravityDreamTask", () => {
	test("runs verify with configured dreamer.antigravity model and effort", async () => {
		const config = parsePluginConfig({
			dreamer: {
				antigravity: {
					model: "gemini-4-carbon-low",
					effort: "high",
				},
			},
		});
		const { runner, calls } = createMockRunner((options) => ({
			ok: true,
			assistantText: "Verified all project memories against the codebase.",
			durationMs: 5,
			meta: { model: options.model },
		}));

		const result = await runAntigravityDreamTask({
			db,
			projectIdentity,
			projectDir: repoDir,
			sessionId: "agy-dream-verify",
			config,
			task: "verify",
			runner,
		});

		expect(result).toEqual({
			ok: true,
			task: "verify",
			model: "gemini-4-carbon-low",
			summary: "Verified all project memories against the codebase.",
		});
		expect(calls).toHaveLength(1);
		expect(calls[0]).toMatchObject({
			agent: "dreamer",
			model: "gemini-4-carbon-low",
			thinkingLevel: "high",
			accountingSessionId: "agy-dream-verify",
			accountingSubagent: "dreamer",
			accountingTask: "verify",
		});
		expect(calls[0]?.userMessage).toContain("verify");
	});

	test("applies dreamer.antigravity.tasks.<task> model and effort overrides", async () => {
		const config = parsePluginConfig({
			dreamer: {
				antigravity: {
					model: "gemini-4-carbon-low",
					effort: "low",
					tasks: {
						verify: {
							model: "companion/ocgo-deepseek-v4.1-flash-low",
							effort: "high",
							timeout_minutes: 5,
						},
					},
				},
			},
		});
		const { runner, calls } = createMockRunner((options) => ({
			ok: true,
			assistantText: "Task override verified.",
			durationMs: 5,
			meta: { model: options.model },
		}));

		const result = await runAntigravityDreamTask({
			db,
			projectIdentity,
			projectDir: repoDir,
			sessionId: "agy-dream-override",
			config,
			task: "verify",
			runner,
		});

		expect(result.ok).toBe(true);
		expect(result.model).toBe("companion/ocgo-deepseek-v4.1-flash-low");
		expect(calls[0]).toMatchObject({
			model: "companion/ocgo-deepseek-v4.1-flash-low",
			thinkingLevel: "high",
		});
	});

	test("rejects unknown task names without invoking the runner", async () => {
		const config = parsePluginConfig({
			dreamer: { antigravity: { model: "gemini-4-carbon-low" } },
		});
		const { runner, calls } = createMockRunner(() => ({
			ok: true,
			assistantText: "unused",
			durationMs: 1,
		}));

		const result = await runAntigravityDreamTask({
			db,
			projectIdentity,
			projectDir: repoDir,
			sessionId: "agy-dream-invalid",
			config,
			task: "not-a-real-task",
			runner,
		});

		expect(result.ok).toBe(false);
		expect(result.error).toContain('Unknown dreamer task "not-a-real-task"');
		expect(calls).toHaveLength(0);
	});

	test("respects dreamer.disable = true", async () => {
		const config = parsePluginConfig({
			dreamer: {
				disable: true,
				antigravity: { model: "gemini-4-carbon-low" },
			},
		});
		const { runner, calls } = createMockRunner(() => ({
			ok: true,
			assistantText: "unused",
			durationMs: 1,
		}));

		const result = await runAntigravityDreamTask({
			db,
			projectIdentity,
			projectDir: repoDir,
			sessionId: "agy-dream-disabled",
			config,
			task: "verify",
			runner,
		});

		expect(result.ok).toBe(false);
		expect(result.error).toContain("dreamer.disable = true");
		expect(calls).toHaveLength(0);
	});

	test("reports missing dreamer.antigravity.model", async () => {
		const config = parsePluginConfig({
			dreamer: {
				tasks: { verify: { schedule: "0 3 * * *" } },
			},
		});
		const { runner, calls } = createMockRunner(() => ({
			ok: true,
			assistantText: "unused",
			durationMs: 1,
		}));

		const result = await runAntigravityDreamTask({
			db,
			projectIdentity,
			projectDir: repoDir,
			sessionId: "agy-dream-missing-model",
			config,
			task: "verify",
			runner,
		});

		expect(result.ok).toBe(false);
		expect(result.error).toContain("No dreamer.antigravity.model configured");
		expect(calls).toHaveLength(0);
	});
});
