import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { execFileSync } from "node:child_process";
import { mkdirSync, mkdtempSync, rmSync, utimesSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { loadPluginConfigDetailed } from "@magic-context/core/config";
import { appendCompartments } from "@magic-context/core/features/magic-context/compartment-storage";
import { insertDreamRun } from "@magic-context/core/features/magic-context/dreamer/storage-dream-runs";
import { insertMemoryIdempotent } from "@magic-context/core/features/magic-context/memory";
import { resolveProjectIdentity } from "@magic-context/core/features/magic-context/memory/project-identity";
import { addNote, updateNote } from "@magic-context/core/features/magic-context/storage";
import {
	closeDatabase,
	LATEST_SUPPORTED_VERSION,
	openDatabaseAsync,
} from "@magic-context/core/features/magic-context/storage-db";
import { recordHistorianRun } from "@magic-context/core/features/magic-context/storage-historian-runs";
import { createPrimer } from "@magic-context/core/features/magic-context/storage-primers";
import type { Database } from "@magic-context/core/shared/sqlite";
import {
	buildPanelSnapshot,
	estimateContextLimitFromModel,
	formatPanelSnapshotSummary,
	PANEL_VERSION,
	scanTranscriptUsage,
	TOKEN_SEGMENT_COLORS,
} from "./panel-data";
import { ensureAntigravityHarness, shutdownAntigravityRuntime } from "./runtime";
import { indexAntigravityTranscript } from "./transcript";

const ENV_KEYS = [
	"XDG_CONFIG_HOME",
	"XDG_DATA_HOME",
	"MAGIC_CONTEXT_TEST_DATA_DIR",
	"MC_AGY_BRAIN_ROOTS",
	"HOME",
	"ANTIGRAVITY_CONVERSATION_ID",
] as const;

let tmpDir: string;
let repoDir: string;
let dbPath: string;
let brainDir: string;
let savedEnv: Record<string, string | undefined>;

function writeUserConfig(config: Record<string, unknown>): void {
	const dir = join(tmpDir, "xdg-config", "cortexkit");
	mkdirSync(dir, { recursive: true });
	writeFileSync(join(dir, "magic-context.jsonc"), JSON.stringify(config, null, 2), "utf8");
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
		"# Architecture\n\nMagic Context uses SQLite FTS5 and embeddings for shared memory.\n",
		"utf8",
	);
	writeFileSync(
		join(dir, "STRUCTURE.md"),
		"# Structure\n\npackages/plugin holds the shared core.\n",
		"utf8",
	);
	execFileSync("git", ["add", "ARCHITECTURE.md", "STRUCTURE.md"], { cwd: dir, env: gitEnv });
	execFileSync("git", ["-c", "commit.gpgsign=false", "commit", "-q", "-m", "init repo"], {
		cwd: dir,
		env: gitEnv,
	});
}

function writeJsonl(path: string, lines: readonly unknown[]): void {
	mkdirSync(join(path, ".."), { recursive: true });
	writeFileSync(path, `${lines.map((line) => JSON.stringify(line)).join("\n")}\n`, "utf8");
}

function sessionTranscriptLines(repoDir: string): unknown[] {
	return [
		{
			step_index: 0,
			type: "USER_INPUT",
			content: `<ADDITIONAL_METADATA>workspace: ${repoDir}</ADDITIONAL_METADATA><USER_REQUEST>Explain the architecture</USER_REQUEST>`,
		},
		{
			step_index: 1,
			type: "PLANNER_RESPONSE",
			model: "gemini-4-carbon-low",
			response: "Inspecting files to explain the architecture.",
			input_tokens: 100,
			cache_read_tokens: 20,
			output_tokens: 12,
			tool_calls: [
				{ id: "call-1", name: "read_file", args: { path: "ARCHITECTURE.md" } },
				{ id: "call-2", name: "update_focus", args: {} },
			],
		},
		{
			step_index: 2,
			type: "GENERIC",
			source: "MODEL",
			content: "Magic Context uses SQLite FTS5 for search and compartments for history.",
		},
		{
			step_index: 3,
			type: "USER_INPUT",
			content: "<USER_REQUEST>How are memories stored?</USER_REQUEST>",
		},
		{
			step_index: 4,
			type: "PLANNER_RESPONSE",
			model: "gemini-4-carbon-low",
			response: "Memories live in the shared context.db SQLite store.",
			input_tokens: 140,
			cache_read_tokens: 30,
			output_tokens: 18,
		},
	];
}

async function getTestDb(): Promise<Database> {
	const db = await openDatabaseAsync({ dbPath });
	if (!db) throw new Error("Expected isolated test database");
	return db;
}

beforeEach(() => {
	savedEnv = {};
	for (const key of ENV_KEYS) savedEnv[key] = process.env[key];
	tmpDir = mkdtempSync(join(tmpdir(), "mc-agy-panel-test-"));
	const configHome = join(tmpDir, "xdg-config");
	const dataHome = join(tmpDir, "xdg-data");
	const tempHome = join(tmpDir, "home");
	brainDir = join(tmpDir, "brain");
	mkdirSync(configHome, { recursive: true });
	mkdirSync(dataHome, { recursive: true });
	mkdirSync(tempHome, { recursive: true });
	mkdirSync(brainDir, { recursive: true });
	process.env.XDG_CONFIG_HOME = configHome;
	process.env.XDG_DATA_HOME = dataHome;
	process.env.MAGIC_CONTEXT_TEST_DATA_DIR = dataHome;
	process.env.MC_AGY_BRAIN_ROOTS = brainDir;
	process.env.HOME = tempHome;
	delete process.env.ANTIGRAVITY_CONVERSATION_ID;

	repoDir = join(tmpDir, "repo");
	dbPath = join(tmpDir, "context.db");
	mkdirSync(repoDir, { recursive: true });
	initTempGitRepo(repoDir);
	writeUserConfig({
		embedding: { provider: "local" },
		memory: { enabled: true },
		historian: {
			antigravity: {
				model: "gemini-4-carbon-low",
				fallback_models: ["claude-sonnet-4-5", "deepseek-chat"],
			},
		},
		dreamer: {
			antigravity: { model: "companion/ocgo-deepseek-v4.1-flash-low" },
		},
	});
	ensureAntigravityHarness();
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

describe("panel-data helpers", () => {
	test("estimates conservative context limits from model IDs", () => {
		expect(estimateContextLimitFromModel("claude-sonnet-4-5")).toEqual({
			limit: 200_000,
			estimated: true,
		});
		expect(estimateContextLimitFromModel("gemini-4-carbon-low")).toEqual({
			limit: 1_000_000,
			estimated: true,
		});
		expect(estimateContextLimitFromModel("companion/deepseek-v3")).toEqual({
			limit: 128_000,
			estimated: true,
		});
		expect(estimateContextLimitFromModel("custom/local-model")).toEqual({
			limit: null,
			estimated: true,
		});
		expect(estimateContextLimitFromModel(null)).toEqual({
			limit: null,
			estimated: true,
		});
	});

	test("scans latest and cumulative planner usage and cache hit rate", () => {
		const txPath = join(tmpDir, "usage.jsonl");
		writeJsonl(txPath, [
			{
				step_index: 0,
				type: "USER_INPUT",
				content: "<USER_REQUEST>First</USER_REQUEST>",
			},
			{
				step_index: 1,
				type: "PLANNER_RESPONSE",
				model: "gemini-4-carbon-low",
				response: "One",
				input_tokens: 100,
				cache_read_tokens: 20,
				output_tokens: 10,
			},
			{
				step_index: 2,
				type: "PLANNER_RESPONSE",
				model: "gemini-4-carbon-low",
				response: "Two",
				input_tokens: 140,
				cache_read_tokens: 30,
				output_tokens: 18,
			},
			{
				step_index: 3,
				type: "PLANNER_RESPONSE",
				model: "gemini-4-carbon-low",
				response: "No usage row",
			},
		]);

		const scan = scanTranscriptUsage(txPath);
		expect(scan.inputTokens).toBe(170); // 140 + 30 cached
		expect(scan.cacheReadTokens).toBe(30);
		expect(scan.outputTokens).toBe(18);
		expect(scan.model).toBe("gemini-4-carbon-low");
		expect(scan.totalInputTokens).toBe(290); // (100+20) + (140+30)
		expect(scan.totalCacheReadTokens).toBe(50);
		expect(scan.stepsWithUsage).toBe(2);
	});
});

describe("buildPanelSnapshot", () => {
	test("builds segmented token breakdown, usage, memories, notes, historian, dreamer, indexing, and sessions", async () => {
		const db = await getTestDb();
		const projectIdentity = resolveProjectIdentity(repoDir, true);
		const sessionId = "panel-session-1";
		const txPath = join(brainDir, sessionId, ".system_generated", "logs", "transcript.jsonl");
		writeJsonl(txPath, sessionTranscriptLines(repoDir));
		indexAntigravityTranscript(db, sessionId, txPath);

		// Create a second, older session without project match.
		const otherSessionId = "other-session-2";
		const otherTxPath = join(
			brainDir,
			otherSessionId,
			".system_generated",
			"logs",
			"transcript.jsonl",
		);
		writeJsonl(otherTxPath, [
			{
				step_index: 0,
				type: "USER_INPUT",
				content: "<USER_REQUEST>Unrelated work on another repository</USER_REQUEST>",
			},
			{
				step_index: 1,
				type: "PLANNER_RESPONSE",
				model: "gemini-4-carbon-low",
				response: "Done with unrelated work.",
				input_tokens: 50,
				cache_read_tokens: 10,
				output_tokens: 5,
			},
		]);
		const older = new Date(Date.now() - 3_600_000);
		utimesSync(otherTxPath, older, older);

		insertMemoryIdempotent(db, {
			projectPath: projectIdentity,
			category: "ARCHITECTURE",
			content: "Magic Context stores shared memories in SQLite context.db.",
			sourceSessionId: sessionId,
		});
		insertMemoryIdempotent(db, {
			projectPath: projectIdentity,
			category: "ARCHITECTURE",
			content: "Compartments render via decay tiers in m[0].",
			sourceSessionId: sessionId,
		});
		insertMemoryIdempotent(db, {
			projectPath: "git:other-project",
			category: "CONSTRAINTS",
			content: "Other project shared constraint.",
			sourceSessionId: "other",
		});
		createPrimer(db, {
			projectPath: projectIdentity,
			question: "Where do memories live?",
			answer: "In the shared SQLite store.",
			totalSupport: 2,
			lastObservedAt: Date.now(),
			sourceCandidateIds: [],
		});

		appendCompartments(db, sessionId, [
			{
				sequence: 1,
				startMessage: 1,
				endMessage: 4,
				startMessageId: "agy-step-0",
				endMessageId: "agy-step-3",
				title: "Architecture overview",
				content: "Summary of architecture discussion.",
				p1: "Summary of architecture discussion.",
			},
			{
				sequence: 2,
				startMessage: 5,
				endMessage: 8,
				startMessageId: "agy-step-4",
				endMessageId: "agy-step-7",
				title: "Memory storage",
				content: "Summary of memory storage.",
				p1: "Summary of memory storage.",
			},
		]);
		recordHistorianRun(db, {
			sessionId,
			harness: "antigravity",
			runKind: "incremental",
			status: "success",
			chunkStartOrdinal: 1,
			chunkEndOrdinal: 4,
			compartmentsProduced: 2,
			factsEmitted: 3,
		});
		insertDreamRun(db, {
			projectPath: projectIdentity,
			startedAt: Date.now() - 120_000,
			finishedAt: Date.now() - 60_000,
			holderId: "holder-1",
			tasks: [
				{
					name: "verify",
					durationMs: 1000,
					resultChars: 120,
					status: "completed",
				},
			],
			tasksSucceeded: 1,
			tasksFailed: 0,
			smartNotesSurfaced: 1,
			smartNotesPending: 1,
		});

		const sessionNote = addNote(db, "session", {
			content: "Follow up on sidebar polish\nWith more details",
			sessionId,
		});
		const smartNote = addNote(db, "smart", {
			content: "Remind user about deployment docs",
			projectPath: projectIdentity,
			sessionId,
			surfaceCondition: "When the user asks about deployment",
		});
		updateNote(
			db,
			smartNote.id,
			{ status: "ready", readyAt: Date.now() },
			{ sessionId, projectPath: projectIdentity },
		);

		const detailed = loadPluginConfigDetailed(repoDir, true);
		const snapshot = buildPanelSnapshot({
			db,
			config: detailed.config,
			detailedConfig: detailed,
			projectDir: repoDir,
			projectIdentity,
			sessionId,
			transcriptPath: txPath,
			brainRoots: [brainDir],
			version: PANEL_VERSION,
			now: 1_700_000_000_000,
		});

		// Meta
		expect(snapshot.meta.version).toBe(PANEL_VERSION);
		expect(snapshot.meta.dbPath).toBe(dbPath);
		expect(snapshot.meta.supportedSchemaVersion).toBe(LATEST_SUPPORTED_VERSION);
		expect(snapshot.meta.projectIdentity).toBe(projectIdentity);
		expect(snapshot.meta.projectDir).toBe(repoDir);
		expect(snapshot.meta.sessionId).toBe(sessionId);
		expect(snapshot.meta.transcriptPath).toBe(txPath);
		expect(snapshot.meta.updatedAt).toBe(1_700_000_000_000);

		// Usage
		expect(snapshot.usage.model).toBe("gemini-4-carbon-low");
		expect(snapshot.usage.inputTokens).toBe(170);
		expect(snapshot.usage.cacheReadTokens).toBe(30);
		expect(snapshot.usage.outputTokens).toBe(18);
		expect(snapshot.usage.totalInputTokens).toBe(290);
		expect(snapshot.usage.totalCacheReadTokens).toBe(50);
		expect(snapshot.usage.contextLimit).toBe(1_000_000);
		expect(snapshot.usage.contextLimitEstimated).toBe(true);
		expect(snapshot.usage.cacheHitRate).toBeGreaterThan(0.17);
		expect(snapshot.usage.cacheHitRate).toBeLessThan(0.18);
		expect(snapshot.usage.usagePercent).toBeCloseTo(0.017, 3);

		// Token breakdown segments + colors
		expect(snapshot.tokenBreakdown.map((s) => s.key)).toEqual([
			"docs",
			"profile",
			"compartments",
			"memories",
			"primers",
			"conversation",
			"toolCalls",
		]);
		expect(snapshot.tokenBreakdown.map((s) => s.color)).toEqual([
			TOKEN_SEGMENT_COLORS.docs,
			TOKEN_SEGMENT_COLORS.profile,
			TOKEN_SEGMENT_COLORS.compartments,
			TOKEN_SEGMENT_COLORS.memories,
			TOKEN_SEGMENT_COLORS.primers,
			TOKEN_SEGMENT_COLORS.conversation,
			TOKEN_SEGMENT_COLORS.toolCalls,
		]);
		const byKey = new Map(snapshot.tokenBreakdown.map((s) => [s.key, s.tokens]));
		expect(byKey.get("docs")).toBeGreaterThan(0);
		expect(byKey.get("compartments")).toBeGreaterThan(0);
		expect(byKey.get("memories")).toBeGreaterThan(0);
		expect(byKey.get("primers")).toBeGreaterThan(0);
		expect(byKey.get("conversation")).toBeGreaterThan(0);
		expect(byKey.get("toolCalls")).toBeGreaterThan(0);
		expect(snapshot.tokenBreakdownTotal).toBe(
			snapshot.tokenBreakdown.reduce((sum, seg) => sum + seg.tokens, 0),
		);

		// Historian
		expect(snapshot.historian.configured).toBe(true);
		expect(snapshot.historian.model).toBe("gemini-4-carbon-low");
		expect(snapshot.historian.fallbackCount).toBe(2);
		expect(snapshot.historian.compartmentCount).toBe(2);
		expect(snapshot.historian.coveredRange).toEqual({ firstStart: 1, lastEnd: 8 });
		expect(snapshot.historian.lastRun).toMatchObject({
			status: "success",
			runKind: "incremental",
			compartmentsProduced: 2,
			factsEmitted: 3,
			rangeStart: 1,
			rangeEnd: 4,
		});

		// Memories
		expect(snapshot.memories.projectActiveCount).toBe(2);
		expect(snapshot.memories.sharedActiveCount).toBe(3);
		expect(snapshot.memories.injectedCount).toBe(2);
		expect(snapshot.memories.categories).toEqual([{ category: "ARCHITECTURE", count: 2 }]);
		expect(snapshot.memories.primersCount).toBe(1);

		// Notes
		expect(snapshot.notes.sessionCount).toBe(1);
		expect(snapshot.notes.readySmartCount).toBe(1);
		expect(snapshot.notes.pendingSmartCount).toBe(0);
		expect(snapshot.notes.items).toHaveLength(2);
		expect(snapshot.notes.items[0]).toMatchObject({
			id: smartNote.id,
			type: "smart",
			status: "ready",
			title: "Remind user about deployment docs",
		});
		expect(snapshot.notes.items[1]).toMatchObject({
			id: sessionNote.id,
			type: "session",
			status: "active",
			title: "Follow up on sidebar polish",
		});

		// Dreamer
		expect(snapshot.dreamer.disabled).toBe(false);
		expect(snapshot.dreamer.model).toBe("companion/ocgo-deepseek-v4.1-flash-low");
		expect(snapshot.dreamer.lastRun).toMatchObject({
			tasksSucceeded: 1,
			tasksFailed: 0,
		});
		expect(snapshot.dreamer.lastRun?.tasks[0]).toMatchObject({
			name: "verify",
			status: "completed",
		});

		// Indexing
		expect(snapshot.indexing.indexedMessages).toBe(4);
		expect(snapshot.indexing.totalMessages).toBe(4);
		expect(snapshot.indexing.embeddingProvider).toBe("local");
		expect(snapshot.indexing.embeddingModel).toBe("Xenova/all-MiniLM-L6-v2");

		// Sessions
		expect(snapshot.sessions).toHaveLength(2);
		expect(snapshot.sessions[0]).toMatchObject({
			id: sessionId,
			title: "Explain the architecture",
			messageCount: 4,
			projectMatch: true,
		});
		expect(snapshot.sessions[1]).toMatchObject({
			id: otherSessionId,
			title: "Unrelated work on another repository",
			messageCount: 2,
		});
		expect(snapshot.sessions[1]?.projectMatch).toBeUndefined();
		expect(snapshot.sessions[0]?.updatedAt).toBeGreaterThanOrEqual(
			snapshot.sessions[1]?.updatedAt ?? 0,
		);

		const summary = formatPanelSnapshotSummary(snapshot);
		expect(summary).toContain("Magic Context Panel");
		expect(summary).toContain(sessionId);
		expect(summary).toContain("2 compartment(s) (1–8)");
		expect(JSON.stringify(snapshot).length).toBeLessThan(1024 * 1024);
	});

	test("handles missing transcript, unknown model, and empty runs safely", async () => {
		const db = await getTestDb();
		const projectIdentity = resolveProjectIdentity(repoDir, true);
		const detailed = loadPluginConfigDetailed(repoDir, true);
		const snapshot = buildPanelSnapshot({
			db,
			config: detailed.config,
			detailedConfig: detailed,
			projectDir: repoDir,
			projectIdentity,
			sessionId: "no-transcript-session",
			transcriptPath: null,
			brainRoots: [brainDir],
		});

		expect(snapshot.usage).toMatchObject({
			inputTokens: 0,
			outputTokens: 0,
			cacheReadTokens: 0,
			totalInputTokens: 0,
			totalCacheReadTokens: 0,
			cacheHitRate: 0,
			contextLimit: null,
			contextLimitEstimated: true,
			model: null,
			usagePercent: null,
		});
		expect(snapshot.historian.lastRun).toBeNull();
		expect(snapshot.historian.coveredRange).toBeNull();
		expect(snapshot.historian.compartmentCount).toBe(0);
		expect(snapshot.dreamer.lastRun).toBeNull();
		expect(snapshot.notes.items).toEqual([]);
		expect(snapshot.indexing.totalMessages).toBe(0);
		const byKey = new Map(snapshot.tokenBreakdown.map((seg) => [seg.key, seg.tokens]));
		expect(byKey.get("docs")).toBeGreaterThan(0);
		expect(byKey.get("profile")).toBe(0);
		expect(byKey.get("compartments")).toBe(0);
		expect(byKey.get("memories")).toBe(0);
		expect(byKey.get("primers")).toBe(0);
		expect(byKey.get("conversation")).toBe(0);
		expect(byKey.get("toolCalls")).toBe(0);
	});
});
