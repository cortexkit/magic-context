import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { execFileSync } from "node:child_process";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import {
	archiveMemory,
	getMemoriesByProject,
	insertMemoryIdempotent,
	queueMemoryMutation,
} from "@magic-context/core/features/magic-context";
import { resolveProjectIdentity } from "@magic-context/core/features/magic-context/memory/project-identity";
import { getLastIndexedOrdinal } from "@magic-context/core/features/magic-context/message-index";
import {
	closeDatabase,
	openDatabaseAsync,
} from "@magic-context/core/features/magic-context/storage-db";
import type { Database } from "@magic-context/core/shared/sqlite";
import { isAutoSearchMessageSelfEcho } from "./context-renderer";
import { handleAntigravityHook } from "./hook-runner";
import {
	createEmptyHookState,
	loadHookState,
	readActiveSessionPointer,
	saveHookState,
	writeActiveSessionPointer,
} from "./hook-state";
import { shutdownAntigravityRuntime } from "./runtime";
import { indexAntigravityTranscript } from "./transcript";

const ENV_KEYS = [
	"XDG_CONFIG_HOME",
	"XDG_DATA_HOME",
	"MAGIC_CONTEXT_TEST_DATA_DIR",
	"MAGIC_CONTEXT_SUBAGENT",
	"MC_AGY_ACTIVE_SESSION_FILE",
	"TMPDIR",
	"TMP",
	"TEMP",
] as const;

let tmpDir: string;
let repoDir: string;
let artifactDir: string;
let dbPath: string;
let savedEnv: Record<string, string | undefined>;

function writeUserConfig(config: Record<string, unknown>): void {
	const dir = join(tmpDir, "xdg-config", "cortexkit");
	mkdirSync(dir, { recursive: true });
	writeFileSync(join(dir, "magic-context.jsonc"), JSON.stringify(config, null, 2), "utf8");
}

function initTempGitRepo(dir: string, architectureText: string): void {
	const gitEnv = {
		...process.env,
		GIT_CONFIG_NOSYSTEM: "1",
		GIT_CONFIG_GLOBAL: "/dev/null",
	};
	execFileSync("git", ["-c", "init.defaultBranch=main", "init", "-q"], { cwd: dir, env: gitEnv });
	execFileSync("git", ["config", "user.email", "test@example.com"], { cwd: dir, env: gitEnv });
	execFileSync("git", ["config", "user.name", "Magic Context Test"], { cwd: dir, env: gitEnv });
	writeFileSync(join(dir, "ARCHITECTURE.md"), architectureText, "utf8");
	execFileSync("git", ["add", "ARCHITECTURE.md"], { cwd: dir, env: gitEnv });
	execFileSync("git", ["-c", "commit.gpgsign=false", "commit", "-q", "-m", "init repo"], {
		cwd: dir,
		env: gitEnv,
	});
}

async function getTestDb(): Promise<Database> {
	const db = await openDatabaseAsync({ dbPath });
	if (!db) throw new Error("Expected isolated test database");
	return db;
}

beforeEach(() => {
	savedEnv = {};
	for (const key of ENV_KEYS) savedEnv[key] = process.env[key];
	tmpDir = mkdtempSync(join(tmpdir(), "mc-agy-test-"));
	const configHome = join(tmpDir, "xdg-config");
	const dataHome = join(tmpDir, "xdg-data");
	const tempHome = join(tmpDir, "tmp");
	mkdirSync(configHome, { recursive: true });
	mkdirSync(dataHome, { recursive: true });
	mkdirSync(tempHome, { recursive: true });
	process.env.XDG_CONFIG_HOME = configHome;
	process.env.XDG_DATA_HOME = dataHome;
	process.env.MAGIC_CONTEXT_TEST_DATA_DIR = dataHome;
	process.env.MC_AGY_ACTIVE_SESSION_FILE = join(tmpDir, "active-session.json");
	process.env.TMPDIR = tempHome;
	process.env.TMP = tempHome;
	process.env.TEMP = tempHome;
	delete process.env.MAGIC_CONTEXT_SUBAGENT;

	repoDir = join(tmpDir, "repo");
	artifactDir = join(tmpDir, "artifact");
	dbPath = join(tmpDir, "context.db");
	mkdirSync(repoDir, { recursive: true });
	mkdirSync(artifactDir, { recursive: true });
	initTempGitRepo(repoDir, "# Architecture\n\nMagic Context uses a shared SQLite FTS5 database.\n");
	writeUserConfig({
		embedding: { provider: "off" },
		memory: { enabled: true },
	});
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

describe("handleAntigravityHook", () => {
	test("returns {} immediately when MAGIC_CONTEXT_SUBAGENT=1 (recursion guard)", async () => {
		process.env.MAGIC_CONTEXT_SUBAGENT = "1";
		const result = await handleAntigravityHook(
			"SessionStart",
			{
				conversationId: "subagent-conv",
				cwd: repoDir,
				artifactDirectoryPath: artifactDir,
			},
			{ dbPath },
		);
		expect(result).toEqual({});
		expect(existsSync(join(artifactDir, "scratch", ".mc_hook_state.json"))).toBe(false);
	});

	test("returns {} immediately on PreInvocation when invocationNum > 0", async () => {
		const result = await handleAntigravityHook(
			"PreInvocation",
			{
				conversationId: "loop-conv",
				cwd: repoDir,
				artifactDirectoryPath: artifactDir,
				invocationNum: 2,
			},
			{ dbPath },
		);
		expect(result).toEqual({});
		expect(existsSync(join(artifactDir, "scratch", ".mc_hook_state.json"))).toBe(false);
	});

	test("SessionStart injects m0 with project memory and ARCHITECTURE.md docs and saves hook state", async () => {
		const db = await getTestDb();
		const projectIdentity = resolveProjectIdentity(repoDir, true);
		const { memory: seeded } = insertMemoryIdempotent(db, {
			projectPath: projectIdentity,
			category: "PROJECT_RULES",
			content: "Always run tests before commit",
			sourceSessionId: "seed",
		});

		const output = await handleAntigravityHook(
			"SessionStart",
			{
				conversationId: "conv-m0",
				cwd: repoDir,
				artifactDirectoryPath: artifactDir,
			},
			{ dbPath },
		);

		const injected = output.injectSteps?.[0]?.systemMessage?.systemMessage ?? "";
		expect(injected).toContain('<magic-context harness="antigravity" slot="m0">');
		expect(injected).toContain("<project-memory>");
		expect(injected).toContain(`- #${seeded.id}: Always run tests before commit`);
		expect(injected).toContain("<project-docs>");
		expect(injected).toContain("ARCHITECTURE.md");
		expect(injected).toContain("Magic Context uses a shared SQLite FTS5 database.");

		const statePath = join(artifactDir, "scratch", ".mc_hook_state.json");
		expect(existsSync(statePath)).toBe(true);
		const rawState = JSON.parse(readFileSync(statePath, "utf8")) as {
			m0Injected: boolean;
			conversationId: string;
			maxMemoryId: number;
			injectedMemoryIds: number[];
		};
		expect(rawState.m0Injected).toBe(true);
		expect(rawState.conversationId).toBe("conv-m0");
		expect(rawState.maxMemoryId).toBe(seeded.id);
		expect(rawState.injectedMemoryIds).toContain(seeded.id);
	});

	test("cache-stable PreInvocation returns {} when unchanged, then injects m1 delta for new memory and archive update", async () => {
		const db = await getTestDb();
		const projectIdentity = resolveProjectIdentity(repoDir, true);
		insertMemoryIdempotent(db, {
			projectPath: projectIdentity,
			category: "PROJECT_RULES",
			content: "Always run tests before commit",
			sourceSessionId: "seed",
		});

		const conversationId = "conv-m1";
		const baseInput = {
			conversationId,
			cwd: repoDir,
			artifactDirectoryPath: artifactDir,
		};

		const m0 = await handleAntigravityHook("SessionStart", baseInput, { dbPath });
		expect(m0.injectSteps?.[0]?.systemMessage?.systemMessage).toContain('slot="m0"');

		// Nothing changed -> no extra injection step.
		const unchanged = await handleAntigravityHook(
			"PreInvocation",
			{ ...baseInput, invocationNum: 0 },
			{ dbPath },
		);
		expect(unchanged).toEqual({});

		// New memory inserted -> m1 delta contains <project-memory-delta>.
		const { memory: added } = insertMemoryIdempotent(db, {
			projectPath: projectIdentity,
			category: "ARCHITECTURE",
			content: "Use WAL mode for SQLite concurrency",
			sourceSessionId: conversationId,
		});
		const delta = await handleAntigravityHook(
			"PreInvocation",
			{ ...baseInput, invocationNum: 0 },
			{ dbPath },
		);
		const deltaText = delta.injectSteps?.[0]?.systemMessage?.systemMessage ?? "";
		expect(deltaText).toContain('<magic-context harness="antigravity" slot="m1">');
		expect(deltaText).toContain("<project-memory-delta>");
		expect(deltaText).toContain(`- #${added.id}: Use WAL mode for SQLite concurrency`);
		expect(deltaText).not.toContain('slot="m0"');

		// Second unchanged PreInvocation after delta -> {}.
		const unchangedAfterDelta = await handleAntigravityHook(
			"PreInvocation",
			{ ...baseInput, invocationNum: 0 },
			{ dbPath },
		);
		expect(unchangedAfterDelta).toEqual({});

		// Archive the added memory and log the mutation -> m1 contains <memory-updates>.
		archiveMemory(db, added.id);
		queueMemoryMutation(db, {
			projectPath: projectIdentity,
			mutationType: "archive",
			targetMemoryId: added.id,
		});
		const archivedDelta = await handleAntigravityHook(
			"PreInvocation",
			{ ...baseInput, invocationNum: 0 },
			{ dbPath },
		);
		const archivedText = archivedDelta.injectSteps?.[0]?.systemMessage?.systemMessage ?? "";
		expect(archivedText).toContain('<magic-context harness="antigravity" slot="m1">');
		expect(archivedText).toContain("<memory-updates>");
		expect(archivedText).toContain(`- Archived memory #${added.id}`);

		// Hook state was persisted for the conversation.
		const persistedState = loadHookState(conversationId, projectIdentity, repoDir, artifactDir);
		expect(persistedState.m0Injected).toBe(true);
		expect(persistedState.maxMemoryId).toBeGreaterThanOrEqual(added.id);
		expect(persistedState.injectedMemoryIds).toContain(added.id);
	});

	test("Stop hook indexes new transcript turns without spawning historian", async () => {
		const db = await getTestDb();
		const conversationId = "conv-stop";
		const transcriptPath = join(tmpDir, "transcript.jsonl");
		const lines = [
			{
				step_index: 0,
				type: "USER_INPUT",
				content: "<USER_REQUEST>Index zephyr architecture notes</USER_REQUEST>",
			},
			{
				step_index: 1,
				type: "PLANNER_RESPONSE",
				model: "gemini-4-carbon-low",
				response: "Indexed zephyr architecture notes into shared FTS.",
				input_tokens: 20,
				output_tokens: 10,
			},
		];
		writeFileSync(transcriptPath, `${lines.map((l) => JSON.stringify(l)).join("\n")}\n`, "utf8");

		const output = await handleAntigravityHook(
			"Stop",
			{
				conversationId,
				cwd: repoDir,
				transcriptPath,
				artifactDirectoryPath: artifactDir,
			},
			{ dbPath, spawnHistorian: false },
		);
		expect(output).toEqual({});
		expect(getLastIndexedOrdinal(db, conversationId)).toBe(2);

		const fts = db
			.prepare("SELECT COUNT(*) AS cnt FROM message_history_fts WHERE session_id = ?")
			.get(conversationId) as { cnt: number };
		expect(fts.cnt).toBe(2);

		const state = loadHookState(conversationId, "unused", repoDir, artifactDir);
		expect(state.lastIndexedStepIndex).toBe(1);
		expect(getMemoriesByProject(db, resolveProjectIdentity(repoDir, true))).toHaveLength(0);
	});

	test("active session pointer round-trips via MC_AGY_ACTIVE_SESSION_FILE and updates from hooks", async () => {
		const pointerPath = join(tmpDir, "custom-pointer.json");
		process.env.MC_AGY_ACTIVE_SESSION_FILE = pointerPath;
		const pointer = {
			conversationId: "pointer-conv-1",
			cwd: repoDir,
			workspacePaths: [repoDir],
			transcriptPath: join(tmpDir, "pointer-transcript.jsonl"),
			artifactDirectoryPath: artifactDir,
			updatedAt: 1_700_000_000_000,
		};
		writeActiveSessionPointer(pointer);
		expect(readActiveSessionPointer()).toEqual(pointer);

		await handleAntigravityHook(
			"SessionStart",
			{
				conversationId: "pointer-conv-hook",
				cwd: repoDir,
				workspacePaths: [repoDir],
				artifactDirectoryPath: artifactDir,
			},
			{ dbPath },
		);
		const afterHook = readActiveSessionPointer();
		expect(afterHook?.conversationId).toBe("pointer-conv-hook");
		expect(afterHook?.cwd).toBe(repoDir);
		expect(afterHook?.workspacePaths).toEqual([repoDir]);
		expect(afterHook?.artifactDirectoryPath).toBe(artifactDir);
		expect(afterHook?.updatedAt).toBeGreaterThan(0);
	});

	test("auto-search suppresses same-session message self-echo and keeps other-session logic", () => {
		const currentSession = "conv-self";
		const query = "zephyr rollout checklist for canary deployments";
		const baseMessage = {
			source: "message" as const,
			score: 0.92,
			messageOrdinal: 1,
			messageId: "agy-step-0",
			role: "user",
		};
		expect(
			isAutoSearchMessageSelfEcho({ ...baseMessage, content: query }, currentSession, query),
		).toBe(true);
		expect(
			isAutoSearchMessageSelfEcho(
				{ ...baseMessage, content: `${query}!`, sessionId: currentSession } as never,
				currentSession,
				query,
			),
		).toBe(true);
		expect(
			isAutoSearchMessageSelfEcho(
				{
					...baseMessage,
					content: "Different architecture notes about canary rollouts",
					sessionId: "other-session",
				} as never,
				currentSession,
				query,
			),
		).toBe(false);
		expect(
			isAutoSearchMessageSelfEcho(
				{
					source: "memory",
					memoryId: 1,
					category: "ARCHITECTURE",
					content: query,
					score: 0.9,
					matchType: "fts",
				},
				currentSession,
				query,
			),
		).toBe(false);
	});

	test("same-session indexed message matching lastUserInput does not self-echo in ctx-search-hint", async () => {
		const db = await getTestDb();
		const conversationId = "conv-self-echo";
		const query = "zephyrqzx canary rollout checklist for deployment";
		const transcriptPath = join(tmpDir, "self-echo-transcript.jsonl");
		const lines = [
			{
				step_index: 0,
				type: "USER_INPUT",
				content: `<USER_REQUEST>${query}</USER_REQUEST>`,
			},
			{
				step_index: 1,
				type: "PLANNER_RESPONSE",
				model: "gemini-4-carbon-low",
				response: "Checking zephyrqzx canary rollout checklist.",
				input_tokens: 20,
				output_tokens: 10,
			},
		];
		writeFileSync(transcriptPath, `${lines.map((l) => JSON.stringify(l)).join("\n")}\n`, "utf8");
		indexAntigravityTranscript(db, conversationId, transcriptPath);

		const baseInput = {
			conversationId,
			cwd: repoDir,
			artifactDirectoryPath: artifactDir,
		};
		await handleAntigravityHook("SessionStart", baseInput, { dbPath });
		const output = await handleAntigravityHook(
			"PreInvocation",
			{ ...baseInput, invocationNum: 0, lastUserInput: query },
			{ dbPath },
		);
		const injected = output.injectSteps?.[0]?.systemMessage?.systemMessage ?? "";
		expect(injected).not.toContain("<ctx-search-hint>");
		expect(output).toEqual({});
	});

	test("auto-search surfaces a relevant project memory when not already injected", async () => {
		const db = await getTestDb();
		const projectIdentity = resolveProjectIdentity(repoDir, true);
		const conversationId = "conv-memory-hint";
		const query = "zephyrqzx canary rollout checklist";
		insertMemoryIdempotent(db, {
			projectPath: projectIdentity,
			category: "ARCHITECTURE",
			content: "Always follow zephyrqzx canary rollout checklist before release.",
			sourceSessionId: "seed",
		});

		saveHookState(
			{
				...createEmptyHookState(conversationId, projectIdentity, repoDir),
				m0Injected: true,
				maxMemoryId: 999_999,
				injectedMemoryIds: [],
			},
			artifactDir,
		);

		const output = await handleAntigravityHook(
			"PreInvocation",
			{
				conversationId,
				cwd: repoDir,
				artifactDirectoryPath: artifactDir,
				invocationNum: 0,
				lastUserInput: query,
			},
			{ dbPath },
		);
		const injected = output.injectSteps?.[0]?.systemMessage?.systemMessage ?? "";
		expect(injected).toContain("<ctx-search-hint>");
		expect(injected).toContain("zephyrqzx");
	});

	test("project memories and USER_DIRECTIVES stay strictly scoped; permanent memories surface", async () => {
		const db = await getTestDb();
		const projectA = resolveProjectIdentity(repoDir, true);
		const repoBDir = join(tmpDir, "repo-b");
		mkdirSync(repoBDir, { recursive: true });
		initTempGitRepo(repoBDir, "# Architecture B\n\nProject B own docs.\n");
		const projectB = resolveProjectIdentity(repoBDir, true);

		insertMemoryIdempotent(db, {
			projectPath: projectA,
			category: "USER_DIRECTIVES",
			content: "Project A directive alpha-unique",
			sourceSessionId: "seed-a",
		});
		insertMemoryIdempotent(db, {
			projectPath: projectA,
			category: "CONSTRAINTS",
			content: "Project A private constraint bravo-unique",
			sourceSessionId: "seed-a",
		});
		const { memory: permanentMemory } = insertMemoryIdempotent(db, {
			projectPath: projectA,
			category: "ARCHITECTURE",
			content: "Project A permanent memory charlie-unique",
			sourceSessionId: "seed-a",
		});
		db.prepare("UPDATE memories SET status = 'permanent' WHERE id = ?").run(permanentMemory.id);

		const artifactB = join(tmpDir, "artifact-b");
		mkdirSync(artifactB, { recursive: true });
		const bInput = {
			conversationId: "conv-project-b",
			cwd: repoBDir,
			artifactDirectoryPath: artifactB,
		};
		const m0B = await handleAntigravityHook("SessionStart", bInput, { dbPath });
		const m0BText = m0B.injectSteps?.[0]?.systemMessage?.systemMessage ?? "";
		expect(m0BText).toContain('slot="m0"');
		expect(m0BText).not.toContain("alpha-unique");
		expect(m0BText).not.toContain("bravo-unique");
		expect(m0BText).not.toContain("charlie-unique");

		// Newly added Project A memory after Project B started must not leak into B's m1 delta.
		insertMemoryIdempotent(db, {
			projectPath: projectA,
			category: "USER_DIRECTIVES",
			content: "Project A delta directive delta-unique",
			sourceSessionId: "seed-a",
		});
		const m1B = await handleAntigravityHook(
			"PreInvocation",
			{ ...bInput, invocationNum: 0 },
			{ dbPath },
		);
		const m1BText = m1B.injectSteps?.[0]?.systemMessage?.systemMessage ?? "";
		expect(m1BText).not.toContain("delta-unique");
		expect(m1BText).not.toContain("alpha-unique");

		// Project A's own m0 includes its USER_DIRECTIVES, project-scoped, and permanent memories.
		const artifactA = join(tmpDir, "artifact-a");
		mkdirSync(artifactA, { recursive: true });
		const m0A = await handleAntigravityHook(
			"SessionStart",
			{
				conversationId: "conv-project-a",
				cwd: repoDir,
				artifactDirectoryPath: artifactA,
			},
			{ dbPath },
		);
		const m0AText = m0A.injectSteps?.[0]?.systemMessage?.systemMessage ?? "";
		expect(m0AText).toContain("USER_DIRECTIVES");
		expect(m0AText).toContain("alpha-unique");
		expect(m0AText).toContain("bravo-unique");
		expect(m0AText).toContain("charlie-unique");
		expect(m0AText).not.toContain("Project B own docs");
		expect(projectB).not.toBe(projectA);
	});
});
