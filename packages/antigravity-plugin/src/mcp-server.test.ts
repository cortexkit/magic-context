import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { execFileSync } from "node:child_process";
import { mkdirSync, mkdtempSync, rmSync, utimesSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { getMemoryById } from "@magic-context/core/features/magic-context/memory";
import { resolveProjectIdentity } from "@magic-context/core/features/magic-context/memory/project-identity";
import {
	closeDatabase,
	LATEST_SUPPORTED_VERSION,
	openDatabaseAsync,
} from "@magic-context/core/features/magic-context/storage-db";
import type { Database } from "@magic-context/core/shared/sqlite";
import { writeActiveSessionPointer } from "./hook-state";
import {
	executeMcpTool,
	executeMcpToolResult,
	handleJsonRpcRequest,
	MCP_TOOLS,
} from "./mcp-server";
import { shutdownAntigravityRuntime } from "./runtime";
import { indexAntigravityTranscript } from "./transcript";

const ENV_KEYS = [
	"XDG_CONFIG_HOME",
	"XDG_DATA_HOME",
	"MAGIC_CONTEXT_TEST_DATA_DIR",
	"MC_AGY_BRAIN_ROOTS",
	"MC_AGY_ACTIVE_SESSION_FILE",
	"MC_SIDEBAR_HTML",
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
		"# Architecture\n\nMagic Context uses SQLite FTS5 for shared search.\n",
		"utf8",
	);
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

function writeExpandTranscript(path: string): void {
	const lines = [
		{
			step_index: 0,
			type: "USER_INPUT",
			content: "<USER_REQUEST>First user prompt</USER_REQUEST>",
		},
		{
			step_index: 1,
			type: "PLANNER_RESPONSE",
			response: "First assistant answer",
		},
		{
			step_index: 2,
			type: "USER_INPUT",
			content: "<USER_REQUEST>Second user prompt</USER_REQUEST>",
		},
		{
			step_index: 3,
			type: "PLANNER_RESPONSE",
			response: "Second assistant answer",
		},
	];
	writeFileSync(path, `${lines.map((line) => JSON.stringify(line)).join("\n")}\n`, "utf8");
}

beforeEach(() => {
	savedEnv = {};
	for (const key of ENV_KEYS) savedEnv[key] = process.env[key];
	tmpDir = mkdtempSync(join(tmpdir(), "mc-agy-test-"));
	const configHome = join(tmpDir, "xdg-config");
	const dataHome = join(tmpDir, "xdg-data");
	const tempHome = join(tmpDir, "home");
	brainDir = join(tempHome, ".gemini", "antigravity", "brain");
	mkdirSync(configHome, { recursive: true });
	mkdirSync(dataHome, { recursive: true });
	mkdirSync(tempHome, { recursive: true });
	mkdirSync(brainDir, { recursive: true });
	process.env.XDG_CONFIG_HOME = configHome;
	process.env.XDG_DATA_HOME = dataHome;
	process.env.MAGIC_CONTEXT_TEST_DATA_DIR = dataHome;
	process.env.MC_AGY_BRAIN_ROOTS = brainDir;
	process.env.MC_AGY_ACTIVE_SESSION_FILE = join(tmpDir, "active-session.json");
	process.env.HOME = tempHome;
	delete process.env.MC_SIDEBAR_HTML;
	delete process.env.ANTIGRAVITY_CONVERSATION_ID;

	repoDir = join(tmpDir, "repo");
	dbPath = join(tmpDir, "context.db");
	mkdirSync(repoDir, { recursive: true });
	initTempGitRepo(repoDir);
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

describe("handleJsonRpcRequest", () => {
	const opts = () => ({ defaultDir: repoDir, dbPath });

	test("supports initialize, ping, notifications, tools/list, and unknown methods", async () => {
		const init = await handleJsonRpcRequest(
			{
				jsonrpc: "2.0",
				id: 1,
				method: "initialize",
				params: { protocolVersion: "2025-03-26" },
			},
			opts(),
		);
		expect(init).toMatchObject({
			jsonrpc: "2.0",
			id: 1,
			result: {
				protocolVersion: "2025-03-26",
				capabilities: { tools: {}, resources: {} },
				serverInfo: { name: "magic-context", version: "0.49.169" },
			},
		});

		const initDefault = await handleJsonRpcRequest(
			{ jsonrpc: "2.0", id: 2, method: "initialize" },
			opts(),
		);
		expect(initDefault).toMatchObject({
			result: { protocolVersion: "2024-11-05" },
		});

		const ping = await handleJsonRpcRequest({ jsonrpc: "2.0", id: 3, method: "ping" }, opts());
		expect(ping).toEqual({ jsonrpc: "2.0", id: 3, result: {} });

		const notification = await handleJsonRpcRequest(
			{ jsonrpc: "2.0", method: "notifications/initialized" },
			opts(),
		);
		expect(notification).toBeNull();

		const listed = await handleJsonRpcRequest(
			{ jsonrpc: "2.0", id: 4, method: "tools/list" },
			opts(),
		);
		const tools = (
			listed as {
				result: {
					tools: Array<{ name: string; _meta?: Record<string, unknown> }>;
				};
			}
		).result.tools;
		expect(tools.map((tool) => tool.name).sort()).toEqual([
			"ctx_dream",
			"ctx_expand",
			"ctx_historian",
			"ctx_memory",
			"ctx_note",
			"ctx_panel",
			"ctx_panel_action",
			"ctx_panel_data",
			"ctx_search",
			"ctx_status",
		]);
		expect(MCP_TOOLS).toHaveLength(10);
		const panelTool = tools.find((tool) => tool.name === "ctx_panel");
		expect(panelTool?._meta).toEqual({
			ui: { resourceUri: "ui://magic-context/sidebar.html" },
			"com.google.antigravity/ui": {
				entrypoints: [
					{ type: "aux_pane", title: "Magic Context" },
					{ type: "global", title: "Magic Context" },
				],
			},
		});
		expect(tools.find((tool) => tool.name === "ctx_panel_data")?._meta).toEqual({
			ui: { visibility: ["app"] },
		});
		expect(tools.find((tool) => tool.name === "ctx_panel_action")?._meta).toEqual({
			ui: { visibility: ["app"] },
		});

		const unknown = await handleJsonRpcRequest(
			{ jsonrpc: "2.0", id: 5, method: "does/not/exist" },
			opts(),
		);
		expect(unknown).toEqual({
			jsonrpc: "2.0",
			id: 5,
			error: { code: -32601, message: "Method not found: does/not/exist" },
		});
	});

	test("dispatches tools/call and flags tool errors", async () => {
		const ok = await handleJsonRpcRequest(
			{
				jsonrpc: "2.0",
				id: 10,
				method: "tools/call",
				params: {
					name: "ctx_memory",
					arguments: {
						action: "write",
						category: "PROJECT_RULES",
						content: "Run lint before filing a pull request",
						session_id: "rpc-session",
					},
				},
			},
			opts(),
		);
		const okResult = ok as {
			result: { content: Array<{ text: string }>; isError?: boolean };
		};
		expect(okResult.result.content[0]?.text).toContain(
			"Saved memory #1 [PROJECT_RULES]: Run lint before filing a pull request",
		);
		expect(okResult.result.isError).toBeUndefined();

		const err = await handleJsonRpcRequest(
			{
				jsonrpc: "2.0",
				id: 11,
				method: "tools/call",
				params: {
					name: "ctx_memory",
					arguments: { action: "write", category: "NOT_A_CATEGORY", content: "x" },
				},
			},
			opts(),
		);
		const errResult = err as {
			result: { content: Array<{ text: string }>; isError?: boolean };
		};
		expect(errResult.result.isError).toBe(true);
		expect(errResult.result.content[0]?.text).toContain("Invalid category");
	});
});

describe("executeMcpTool — ctx_memory", () => {
	test("writes, lists, gets, updates (supersedes + logs mutation), archives, and handles duplicates", async () => {
		const db = await getTestDb();
		const projectIdentity = resolveProjectIdentity(repoDir, true);
		const opts = { defaultDir: repoDir, dbPath };
		const sessionId = "memory-session";

		const writeOut = await executeMcpTool(
			"ctx_memory",
			{
				action: "write",
				category: "ARCHITECTURE",
				content: "Use zephyr pipelines for deployment orchestration",
				session_id: sessionId,
			},
			opts,
		);
		expect(writeOut).toContain("Saved memory #1 [ARCHITECTURE]:");
		const memId = 1;

		const listOut = await executeMcpTool(
			"ctx_memory",
			{ action: "list", session_id: sessionId },
			opts,
		);
		expect(listOut).toContain("Found 1 memory:");
		expect(listOut).toContain("#1 [ARCHITECTURE] (active, verify=unverified)");
		expect(listOut).toContain("Use zephyr pipelines for deployment orchestration");

		const getOut = await executeMcpTool(
			"ctx_memory",
			{ action: "get", ids: [memId], session_id: sessionId },
			opts,
		);
		expect(getOut).toContain("#1 [ARCHITECTURE] (active, verify=unverified)");

		const updateOut = await executeMcpTool(
			"ctx_memory",
			{
				action: "update",
				id: memId,
				content: "Use zephyr pipelines with canary rollout and automatic rollback",
				session_id: sessionId,
			},
			opts,
		);
		expect(updateOut).toBe(
			"Updated memory #1 → superseded by #2 [ARCHITECTURE]: Use zephyr pipelines with canary rollout and automatic rollback",
		);
		expect(getMemoryById(db, memId)?.status).toBe("archived");
		expect(getMemoryById(db, memId)?.supersededByMemoryId).toBe(2);
		expect(getMemoryById(db, 2)?.status).toBe("active");
		expect(getMemoryById(db, 2)?.projectPath).toBe(projectIdentity);

		const supersededMutation = db
			.prepare(
				"SELECT mutation_type, target_memory_id, superseded_by_id FROM memory_mutation_log WHERE mutation_type = 'superseded' ORDER BY id DESC LIMIT 1",
			)
			.get() as {
			mutation_type: string;
			target_memory_id: number;
			superseded_by_id: number | null;
		};
		expect(supersededMutation).toEqual({
			mutation_type: "superseded",
			target_memory_id: memId,
			superseded_by_id: 2,
		});

		const archiveOut = await executeMcpTool(
			"ctx_memory",
			{ action: "archive", id: 2, session_id: sessionId },
			opts,
		);
		expect(archiveOut).toBe("Archived memory #2 [ARCHITECTURE].");
		expect(getMemoryById(db, 2)?.status).toBe("archived");
		const archiveMutation = db
			.prepare(
				"SELECT mutation_type, target_memory_id FROM memory_mutation_log WHERE mutation_type = 'archive' ORDER BY id DESC LIMIT 1",
			)
			.get() as { mutation_type: string; target_memory_id: number };
		expect(archiveMutation).toEqual({
			mutation_type: "archive",
			target_memory_id: 2,
		});

		// Duplicate write increments seen_count on the existing active memory.
		const dupContent = "Duplicate detection uses normalized content hashes";
		const firstDup = await executeMcpTool(
			"ctx_memory",
			{
				action: "write",
				category: "CONSTRAINTS",
				content: dupContent,
				session_id: sessionId,
			},
			opts,
		);
		expect(firstDup).toContain("Saved memory #3 [CONSTRAINTS]:");
		expect(getMemoryById(db, 3)?.seenCount).toBe(1);

		const secondDup = await executeMcpTool(
			"ctx_memory",
			{
				action: "write",
				category: "CONSTRAINTS",
				content: dupContent,
				session_id: sessionId,
			},
			opts,
		);
		expect(secondDup).toBe("Memory already exists as #3 [CONSTRAINTS] (seen_count incremented).");
		expect(getMemoryById(db, 3)?.seenCount).toBe(2);

		const invalidCategory = await executeMcpTool(
			"ctx_memory",
			{ action: "write", category: "BOGUS", content: "nope", session_id: sessionId },
			opts,
		);
		expect(invalidCategory).toContain("Error: Invalid category");

		const missingContent = await executeMcpTool(
			"ctx_memory",
			{ action: "write", category: "ARCHITECTURE", content: "  ", session_id: sessionId },
			opts,
		);
		expect(missingContent).toBe("Error: 'content' is required for write.");
	});
});

describe("executeMcpTool — ctx_search", () => {
	test("searches memories and indexed Antigravity transcript messages via FTS and resolves #id lookups", async () => {
		const db = await getTestDb();
		const opts = { defaultDir: repoDir, dbPath };
		const sessionId = "search-session";

		const writeOut = await executeMcpTool(
			"ctx_memory",
			{
				action: "write",
				category: "ARCHITECTURE",
				content: "Zephyr deployment pipelines rely on FTS5 fallback when embeddings are off",
				session_id: sessionId,
			},
			opts,
		);
		expect(writeOut).toContain("Saved memory #1 [ARCHITECTURE]:");

		const transcriptPath = join(tmpDir, "search-transcript.jsonl");
		const lines = [
			{
				step_index: 0,
				type: "USER_INPUT",
				content: "<USER_REQUEST>Document the zephyr architecture notes</USER_REQUEST>",
			},
			{
				step_index: 1,
				type: "PLANNER_RESPONSE",
				response: "Zephyr architecture notes are indexed for cross-harness search.",
			},
		];
		writeFileSync(
			transcriptPath,
			`${lines.map((line) => JSON.stringify(line)).join("\n")}\n`,
			"utf8",
		);
		const indexed = indexAntigravityTranscript(db, sessionId, transcriptPath);
		expect(indexed.indexedCount).toBe(2);

		const memorySearch = await executeMcpTool(
			"ctx_search",
			{
				query: "zephyr",
				sources: ["memory"],
				session_id: sessionId,
			},
			opts,
		);
		expect(memorySearch).toContain('Found 1 result for "zephyr"');
		expect(memorySearch).toContain("[1] [memory]");
		expect(memorySearch).toContain("id=1 category=ARCHITECTURE");
		expect(memorySearch).toContain("Zephyr deployment pipelines rely on FTS5 fallback");

		const messageSearch = await executeMcpTool(
			"ctx_search",
			{
				query: "zephyr",
				sources: ["message"],
				session_id: sessionId,
			},
			opts,
		);
		expect(messageSearch).toContain("[1] [message]");
		expect(messageSearch).toContain("ordinal=");
		expect(messageSearch).toContain("zephyr");

		const idLookup = await executeMcpTool(
			"ctx_search",
			{
				query: "#1",
				session_id: sessionId,
			},
			opts,
		);
		expect(idLookup).toContain("[1] [memory]");
		expect(idLookup).toContain("id=1 category=ARCHITECTURE");
		expect(idLookup).toContain("Zephyr deployment pipelines rely on FTS5 fallback");

		const emptyQuery = await executeMcpTool(
			"ctx_search",
			{ query: "   ", session_id: sessionId },
			opts,
		);
		expect(emptyQuery).toBe("Error: 'query' is required.");
	});
});

describe("executeMcpTool — ctx_note", () => {
	test("writes, reads, updates, and dismisses session notes", async () => {
		const opts = { defaultDir: repoDir, dbPath };
		const sessionId = "note-session";

		const writeOut = await executeMcpTool(
			"ctx_note",
			{
				action: "write",
				content: "Follow up on release checklist",
				session_id: sessionId,
			},
			opts,
		);
		expect(writeOut).toBe("Saved session note #1.");

		const readOut = await executeMcpTool(
			"ctx_note",
			{ action: "read", session_id: sessionId },
			opts,
		);
		expect(readOut).toContain("#1 (session/active): Follow up on release checklist");

		const updateOut = await executeMcpTool(
			"ctx_note",
			{
				action: "update",
				note_ids: [1],
				content: "Follow up on updated release checklist",
				session_id: sessionId,
			},
			opts,
		);
		expect(updateOut).toBe("Updated note #1.");

		const readUpdated = await executeMcpTool(
			"ctx_note",
			{ action: "read", session_id: sessionId },
			opts,
		);
		expect(readUpdated).toContain("#1 (session/active): Follow up on updated release checklist");

		const dismissOut = await executeMcpTool(
			"ctx_note",
			{ action: "dismiss", note_ids: [1], session_id: sessionId },
			opts,
		);
		expect(dismissOut).toBe("Dismissed 1 of 1 notes.");

		const readActive = await executeMcpTool(
			"ctx_note",
			{ action: "read", session_id: sessionId },
			opts,
		);
		expect(readActive).toBe("No notes found.");

		const readDismissed = await executeMcpTool(
			"ctx_note",
			{ action: "read", filter: "dismissed", session_id: sessionId },
			opts,
		);
		expect(readDismissed).toContain(
			"#1 (session/dismissed): Follow up on updated release checklist",
		);
	});

	test("saves smart notes with surface_condition and surfaces pending/compiled metadata", async () => {
		const opts = { defaultDir: repoDir, dbPath };
		const sessionId = "smart-note-session";

		const smartOut = await executeMcpTool(
			"ctx_note",
			{
				action: "write",
				content: "Remind user about release docs",
				surface_condition: "When the user asks about deployment",
				session_id: sessionId,
			},
			opts,
		);
		expect(smartOut).toContain("Saved smart note #1 (status=pending).");

		const pendingRead = await executeMcpTool(
			"ctx_note",
			{ action: "read", filter: "pending", session_id: sessionId },
			opts,
		);
		expect(pendingRead).toContain(
			"#1 (smart/pending) [condition: When the user asks about deployment]: Remind user about release docs",
		);

		const compiledOut = await executeMcpTool(
			"ctx_note",
			{
				action: "write",
				content: "Check architecture doc for SQLite",
				surface_condition: 'file "ARCHITECTURE.md" contains "SQLite"',
				session_id: sessionId,
			},
			opts,
		);
		expect(compiledOut).toContain("Saved smart note #2 (status=pending).");
		expect(compiledOut).toContain("Retina provider: local-fs");

		const dismissAll = await executeMcpTool(
			"ctx_note",
			{ action: "dismiss", note_ids: [1, 2], session_id: sessionId },
			opts,
		);
		expect(dismissAll).toBe("Dismissed 2 of 2 notes.");
	});
});

describe("executeMcpTool — ctx_expand & ctx_status", () => {
	test("expands single message ordinal and inclusive start..end range from transcript.jsonl", async () => {
		const opts = { defaultDir: repoDir, dbPath };
		const sessionId = "expand-session";
		const transcriptPath = join(tmpDir, "expand-transcript.jsonl");
		writeExpandTranscript(transcriptPath);

		const single = await executeMcpTool(
			"ctx_expand",
			{
				session_id: sessionId,
				transcript_path: transcriptPath,
				message: 2,
			},
			opts,
		);
		expect(single).toBe("[2] A: First assistant answer");

		const range = await executeMcpTool(
			"ctx_expand",
			{
				session_id: sessionId,
				transcript_path: transcriptPath,
				start: 1,
				end: 3,
			},
			opts,
		);
		expect(range).toBe(
			[
				"[1] U: First user prompt",
				"[2] A: First assistant answer",
				"[3] U: Second user prompt",
			].join("\n\n"),
		);
		expect(range).not.toContain("Second assistant answer");

		const missingRange = await executeMcpTool(
			"ctx_expand",
			{
				session_id: sessionId,
				transcript_path: transcriptPath,
				message: 99,
			},
			opts,
		);
		expect(missingRange).toBe("No messages in range 99-99 (transcript has 4 messages).");
	});

	test("ctx_status reports database path, schema version, project identity, and memory counts", async () => {
		writeUserConfig({
			embedding: { provider: "off" },
			memory: { enabled: true },
			historian: { antigravity: { model: "gemini-4-carbon-low" } },
			dreamer: { antigravity: { model: "companion/ocgo-deepseek-v4.1-flash-low" } },
		});
		const db = await getTestDb();
		const projectIdentity = resolveProjectIdentity(repoDir, true);
		const opts = { defaultDir: repoDir, dbPath };
		const sessionId = "status-session";

		await executeMcpTool(
			"ctx_memory",
			{
				action: "write",
				category: "ARCHITECTURE",
				content: "Status check memory",
				session_id: sessionId,
			},
			opts,
		);

		const status = await executeMcpTool("ctx_status", { session_id: sessionId }, opts);
		expect(status).toContain("# Magic Context Status (Antigravity)");
		expect(status).toContain(`- Database: \`${dbPath}\` (schema v`);
		expect(status).toContain(`supported v${LATEST_SUPPORTED_VERSION})`);
		expect(status).toContain(`- Project identity: \`${projectIdentity}\` (${repoDir})`);
		expect(status).toContain(`- Session ID: \`${sessionId}\``);
		expect(status).toContain("- Active memories (this project): 1 (ARCHITECTURE=1)");
		expect(status).toContain("- Active memories (all projects in shared store): 1");
		expect(status).toContain("- Embeddings: provider=`off`");
		expect(status).toContain("- Historian (antigravity): `gemini-4-carbon-low`");
		expect(status).toContain("- Dreamer (antigravity): `companion/ocgo-deepseek-v4.1-flash-low`");
		expect(status).toContain("- Config load status: user=`ok`, project=`ok`");
		expect(db).toBeDefined();
	});
});

describe("MCP resources — Magic Context sidebar app", () => {
	test("lists ui://magic-context/sidebar.html and reads text/html;profile=mcp-app HTML", async () => {
		const listed = await handleJsonRpcRequest(
			{ jsonrpc: "2.0", id: 20, method: "resources/list" },
			{ defaultDir: repoDir, dbPath },
		);
		expect(listed).toEqual({
			jsonrpc: "2.0",
			id: 20,
			result: {
				resources: [
					{
						uri: "ui://magic-context/sidebar.html",
						name: "Magic Context Sidebar",
						description:
							"Live context summary, segmented token breakdown, memories, compartments, historian/dreamer status, notes, and quick search.",
						mimeType: "text/html;profile=mcp-app",
						_meta: { ui: { prefersBorder: false } },
					},
				],
			},
		});

		const htmlPath = join(tmpDir, "sidebar-fixture.html");
		const htmlBody =
			"<!doctype html><html><body><script>console.log('mc-sidebar');</script></body></html>";
		writeFileSync(htmlPath, htmlBody, "utf8");
		process.env.MC_SIDEBAR_HTML = htmlPath;

		const read = await handleJsonRpcRequest(
			{
				jsonrpc: "2.0",
				id: 21,
				method: "resources/read",
				params: { uri: "ui://magic-context/sidebar.html" },
			},
			{ defaultDir: repoDir, dbPath },
		);
		expect(read).toEqual({
			jsonrpc: "2.0",
			id: 21,
			result: {
				contents: [
					{
						uri: "ui://magic-context/sidebar.html",
						mimeType: "text/html;profile=mcp-app",
						text: htmlBody,
						_meta: { ui: { prefersBorder: false } },
					},
				],
			},
		});
	});

	test("returns clear errors for unknown resource URI and missing HTML file", async () => {
		const unknown = await handleJsonRpcRequest(
			{
				jsonrpc: "2.0",
				id: 22,
				method: "resources/read",
				params: { uri: "ui://magic-context/unknown.html" },
			},
			{ defaultDir: repoDir, dbPath },
		);
		expect(unknown).toMatchObject({
			jsonrpc: "2.0",
			id: 22,
			error: { code: -32602 },
		});

		process.env.MC_SIDEBAR_HTML = join(tmpDir, "missing-sidebar.html");
		const missing = await handleJsonRpcRequest(
			{
				jsonrpc: "2.0",
				id: 23,
				method: "resources/read",
				params: { uri: "ui://magic-context/sidebar.html" },
			},
			{ defaultDir: repoDir, dbPath },
		);
		const missingErr = missing as { error?: { code: number; message: string } };
		expect(missingErr.error?.code).toBe(-32603);
		expect(missingErr.error?.message).toContain("sidebar HTML not found");
	});
});

describe("executeMcpToolResult — ctx_panel, ctx_panel_data, ctx_panel_action", () => {
	test("ctx_panel returns concise text and structuredContent snapshot under 1 MiB", async () => {
		writeUserConfig({
			embedding: { provider: "off" },
			memory: { enabled: true },
			historian: { antigravity: { model: "gemini-4-carbon-low" } },
		});
		const opts = { defaultDir: repoDir, dbPath };
		const sessionId = "panel-mcp-session";
		const transcriptPath = join(
			brainDir,
			sessionId,
			".system_generated",
			"logs",
			"transcript.jsonl",
		);
		mkdirSync(join(transcriptPath, ".."), { recursive: true });
		const lines = [
			{
				step_index: 0,
				type: "USER_INPUT",
				content: "<USER_REQUEST>Show the Magic Context panel</USER_REQUEST>",
			},
			{
				step_index: 1,
				type: "PLANNER_RESPONSE",
				model: "gemini-4-carbon-low",
				response: "Opening the panel.",
				input_tokens: 100,
				cache_read_tokens: 25,
				output_tokens: 10,
			},
		];
		writeFileSync(
			transcriptPath,
			`${lines.map((line) => JSON.stringify(line)).join("\n")}\n`,
			"utf8",
		);

		const rpc = await handleJsonRpcRequest(
			{
				jsonrpc: "2.0",
				id: 30,
				method: "tools/call",
				params: { name: "ctx_panel", arguments: { session_id: sessionId } },
			},
			opts,
		);
		const result = (
			rpc as {
				result: {
					content: Array<{ type: string; text: string }>;
					structuredContent?: Record<string, unknown>;
					isError?: boolean;
				};
			}
		).result;
		expect(result.isError).toBeUndefined();
		expect(result.content[0]?.text).toContain("# Magic Context Panel");
		expect(result.structuredContent).toBeDefined();
		expect(JSON.stringify(result.structuredContent).length).toBeLessThan(1024 * 1024);
		expect(result.structuredContent).toMatchObject({
			meta: { sessionId },
			usage: { model: "gemini-4-carbon-low", inputTokens: 125, cacheReadTokens: 25 },
			historian: { configured: true, model: "gemini-4-carbon-low" },
			memories: { projectActiveCount: 0, sharedActiveCount: 0 },
		});
		const breakdown = result.structuredContent?.tokenBreakdown as
			| Array<{ key: string; color: string }>
			| undefined;
		expect(breakdown?.map((seg) => seg.key)).toEqual([
			"docs",
			"profile",
			"compartments",
			"memories",
			"primers",
			"conversation",
			"toolCalls",
		]);
		expect(breakdown?.find((seg) => seg.key === "conversation")?.color).toBe("#f87171");
		expect(breakdown?.find((seg) => seg.key === "toolCalls")?.color).toBe("#fb923c");
	});

	test("ctx_panel_data returns fresh snapshot reflecting newly written memory and note", async () => {
		const opts = { defaultDir: repoDir, dbPath };
		const sessionId = "panel-data-session";

		await executeMcpTool(
			"ctx_memory",
			{
				action: "write",
				category: "CONSTRAINTS",
				content: "Never touch the live context.db from tests",
				session_id: sessionId,
			},
			opts,
		);
		await executeMcpTool(
			"ctx_note",
			{
				action: "write",
				content: "Remember to verify sidebar.html size",
				session_id: sessionId,
			},
			opts,
		);

		const res = await executeMcpToolResult("ctx_panel_data", { session_id: sessionId }, opts);
		expect(res.isError).toBeUndefined();
		expect(res.content[0]?.text).toContain("1/1 injected (1 shared across OC/Pi/AGY)");
		const snapshot = res.structuredContent as {
			sessionId?: string;
			memories: { projectActiveCount: number; sharedActiveCount: number };
			notes: { sessionCount: number; items: Array<{ title: string; status: string }> };
			meta: { sessionId: string };
		};
		expect(snapshot.meta.sessionId).toBe(sessionId);
		expect(snapshot.memories.projectActiveCount).toBe(1);
		expect(snapshot.memories.sharedActiveCount).toBe(1);
		expect(snapshot.notes.sessionCount).toBe(1);
		expect(snapshot.notes.items[0]?.title).toBe("Remember to verify sidebar.html size");
		expect(snapshot.notes.items[0]?.status).toBe("active");
	});

	test("ctx_panel_action supports search, dismiss_note, unknown action, and dream failure with snapshot", async () => {
		const opts = { defaultDir: repoDir, dbPath };
		const sessionId = "panel-action-session";

		await executeMcpTool(
			"ctx_memory",
			{
				action: "write",
				category: "ARCHITECTURE",
				content: "Zephyr pipelines coordinate deployment steps",
				session_id: sessionId,
			},
			opts,
		);
		await executeMcpTool(
			"ctx_note",
			{
				action: "write",
				content: "Dismiss me from the sidebar",
				session_id: sessionId,
			},
			opts,
		);

		const search = await executeMcpToolResult(
			"ctx_panel_action",
			{ action: "search", query: "zephyr", session_id: sessionId },
			opts,
		);
		const searchSc = search.structuredContent as {
			ok: boolean;
			action: string;
			message: string;
			results?: Array<{ source: string; title: string; snippet: string }>;
			snapshot: { notes: { sessionCount: number } };
		};
		expect(searchSc.ok).toBe(true);
		expect(searchSc.action).toBe("search");
		expect(searchSc.message).toContain('Found 1 result for "zephyr"');
		expect(searchSc.results?.[0]).toMatchObject({
			source: "memory",
			title: "#1 · ARCHITECTURE",
		});
		expect(searchSc.results?.[0]?.snippet).toContain("Zephyr pipelines");
		expect(searchSc.snapshot.notes.sessionCount).toBe(1);

		const dismiss = await executeMcpToolResult(
			"ctx_panel_action",
			{ action: "dismiss_note", note_id: 1, session_id: sessionId },
			opts,
		);
		const dismissSc = dismiss.structuredContent as {
			ok: boolean;
			action: string;
			message: string;
			snapshot: { notes: { sessionCount: number; items: unknown[] } };
		};
		expect(dismissSc.ok).toBe(true);
		expect(dismissSc.action).toBe("dismiss_note");
		expect(dismissSc.message).toBe("Dismissed note #1.");
		expect(dismissSc.snapshot.notes.sessionCount).toBe(0);
		expect(dismissSc.snapshot.notes.items).toEqual([]);

		const unknown = await executeMcpToolResult(
			"ctx_panel_action",
			{ action: "bogus_action", session_id: sessionId },
			opts,
		);
		const unknownSc = unknown.structuredContent as { ok: boolean; message: string };
		expect(unknownSc.ok).toBe(false);
		expect(unknownSc.message).toContain('Unknown panel action "bogus_action"');

		// No dreamer.antigravity.model configured in the default test config.
		const dream = await executeMcpToolResult(
			"ctx_panel_action",
			{ action: "dream_verify", session_id: sessionId },
			opts,
		);
		const dreamSc = dream.structuredContent as {
			ok: boolean;
			action: string;
			message: string;
			snapshot: { meta: { sessionId: string } };
		};
		expect(dreamSc.ok).toBe(false);
		expect(dreamSc.action).toBe("dream_verify");
		expect(dreamSc.message).toContain("Dreamer(verify) failed");
		expect(dreamSc.snapshot.meta.sessionId).toBe(sessionId);
	});

	test("ctx_panel({}) resolves active-session pointer conversationId, transcriptPath, and cwd", async () => {
		writeUserConfig({
			embedding: { provider: "off" },
			memory: { enabled: true },
		});
		const db = await getTestDb();
		const projectIdentity = resolveProjectIdentity(repoDir, true);
		const sessionId = "pointer-panel-session";
		const transcriptPath = join(
			tmpDir,
			"custom-brain",
			sessionId,
			".system_generated",
			"logs",
			"transcript.jsonl",
		);
		mkdirSync(join(transcriptPath, ".."), { recursive: true });
		const lines = [
			{
				step_index: 0,
				type: "USER_INPUT",
				content: "<USER_REQUEST>Show active pointer panel</USER_REQUEST>",
			},
			{
				step_index: 1,
				type: "PLANNER_RESPONSE",
				model: "gemini-4-carbon-low",
				response: "Reading active pointer session snapshot.",
				input_tokens: 120,
				cache_read_tokens: 40,
				output_tokens: 15,
				tool_calls: [{ id: "call-1", name: "read_file", args: { path: "ARCHITECTURE.md" } }],
			},
			{
				step_index: 2,
				type: "GENERIC",
				source: "MODEL",
				content: "Magic Context uses SQLite FTS5 for search.",
			},
		];
		writeFileSync(
			transcriptPath,
			`${lines.map((line) => JSON.stringify(line)).join("\n")}\n`,
			"utf8",
		);
		await executeMcpTool(
			"ctx_memory",
			{
				action: "write",
				category: "ARCHITECTURE",
				content: "Active pointer memory is visible to panel",
				session_id: sessionId,
			},
			{ defaultDir: repoDir, dbPath },
		);
		expect(projectIdentity).toContain("git:");

		const wrongDir = join(tmpDir, "plugin-install-dir");
		mkdirSync(wrongDir, { recursive: true });
		writeActiveSessionPointer({
			conversationId: sessionId,
			cwd: repoDir,
			transcriptPath,
			updatedAt: Date.now(),
		});

		const res = await executeMcpToolResult("ctx_panel", {}, { defaultDir: wrongDir, dbPath });
		expect(res.isError).toBeUndefined();
		const snapshot = res.structuredContent as {
			meta: { sessionId: string; projectDir: string; transcriptPath: string | null };
			usage: { inputTokens: number; cacheReadTokens: number; model: string | null };
			tokenBreakdown: Array<{ key: string; tokens: number }>;
			memories: { injectedCount: number; projectActiveCount: number };
		};
		expect(snapshot.meta.sessionId).toBe(sessionId);
		expect(snapshot.meta.projectDir).toBe(repoDir);
		expect(snapshot.meta.transcriptPath).toBe(transcriptPath);
		expect(snapshot.usage.model).toBe("gemini-4-carbon-low");
		expect(snapshot.usage.inputTokens).toBe(160);
		expect(snapshot.usage.cacheReadTokens).toBe(40);
		expect(snapshot.memories.projectActiveCount).toBe(1);
		expect(snapshot.memories.injectedCount).toBe(1);
		const byKey = new Map(snapshot.tokenBreakdown.map((seg) => [seg.key, seg.tokens]));
		expect(byKey.get("docs")).toBeGreaterThan(0);
		expect(byKey.get("memories")).toBeGreaterThan(0);
		expect(byKey.get("conversation")).toBeGreaterThan(0);
		expect(byKey.get("toolCalls")).toBeGreaterThan(0);
		expect(db).toBeDefined();
	});

	test("ctx_panel({}) without a pointer falls back to newest scanned brain session", async () => {
		writeUserConfig({
			embedding: { provider: "off" },
			memory: { enabled: true },
		});
		const pointerPath = process.env.MC_AGY_ACTIVE_SESSION_FILE ?? "";
		if (pointerPath) rmSync(pointerPath, { force: true });

		const writeSession = (id: string, prompt: string) => {
			const txPath = join(brainDir, id, ".system_generated", "logs", "transcript.jsonl");
			mkdirSync(join(txPath, ".."), { recursive: true });
			const lines = [
				{
					step_index: 0,
					type: "USER_INPUT",
					content: `<USER_REQUEST>${prompt}</USER_REQUEST>`,
				},
				{
					step_index: 1,
					type: "PLANNER_RESPONSE",
					model: "gemini-4-carbon-low",
					response: `Answer for ${id}`,
					input_tokens: 80,
					cache_read_tokens: 20,
					output_tokens: 8,
				},
			];
			writeFileSync(txPath, `${lines.map((line) => JSON.stringify(line)).join("\n")}\n`, "utf8");
			return txPath;
		};
		const olderTx = writeSession("older-session-abc", "Older conversation");
		writeSession("newest-session-xyz", "Newest conversation");
		const older = new Date(Date.now() - 3_600_000);
		utimesSync(olderTx, older, older);
		const newestTx = join(
			brainDir,
			"newest-session-xyz",
			".system_generated",
			"logs",
			"transcript.jsonl",
		);
		const now = new Date();
		utimesSync(newestTx, now, now);

		const res = await executeMcpToolResult("ctx_panel", {}, { defaultDir: repoDir, dbPath });
		expect(res.isError).toBeUndefined();
		const snapshot = res.structuredContent as {
			meta: { sessionId: string; transcriptPath: string | null };
			usage: { inputTokens: number; cacheReadTokens: number; model: string | null };
			tokenBreakdown: Array<{ key: string; tokens: number }>;
		};
		expect(snapshot.meta.sessionId).toBe("newest-session-xyz");
		expect(snapshot.meta.sessionId).not.toBe("antigravity-mcp-default");
		expect(snapshot.meta.transcriptPath).toBe(newestTx);
		expect(snapshot.usage.inputTokens).toBe(100);
		expect(snapshot.usage.model).toBe("gemini-4-carbon-low");
		const conversationTokens =
			snapshot.tokenBreakdown.find((seg) => seg.key === "conversation")?.tokens ?? 0;
		expect(conversationTokens).toBeGreaterThan(0);
	});

	test("permanent project memories are counted by ctx_status and ctx_panel_data", async () => {
		const db = await getTestDb();
		const opts = { defaultDir: repoDir, dbPath };
		const sessionId = "permanent-memory-session";
		await executeMcpTool(
			"ctx_memory",
			{
				action: "write",
				category: "PROJECT_RULES",
				content: "Permanent rule survives dreamer cleanup",
				session_id: sessionId,
			},
			opts,
		);
		db.prepare("UPDATE memories SET status = 'permanent' WHERE id = 1").run();

		const status = await executeMcpTool("ctx_status", { session_id: sessionId }, opts);
		expect(status).toContain("- Active memories (this project): 1 (PROJECT_RULES=1)");
		expect(status).toContain("- Active memories (all projects in shared store): 1");

		const panel = await executeMcpToolResult("ctx_panel_data", { session_id: sessionId }, opts);
		const snapshot = panel.structuredContent as {
			memories: { projectActiveCount: number; sharedActiveCount: number; injectedCount: number };
		};
		expect(snapshot.memories.projectActiveCount).toBe(1);
		expect(snapshot.memories.sharedActiveCount).toBe(1);
		expect(snapshot.memories.injectedCount).toBe(1);
	});
});
