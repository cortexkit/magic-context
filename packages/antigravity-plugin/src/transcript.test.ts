import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { getLastIndexedOrdinal } from "@magic-context/core/features/magic-context/message-index";
import {
	closeDatabase,
	openDatabaseAsync,
} from "@magic-context/core/features/magic-context/storage-db";
import {
	cleanAntigravityUserInput,
	createAntigravityRawMessageProvider,
	formatRawMessageTranscript,
	indexAntigravityTranscript,
	parseAntigravityTranscript,
	resolveTranscriptPath,
} from "./transcript";

const ENV_KEYS = [
	"XDG_CONFIG_HOME",
	"XDG_DATA_HOME",
	"MAGIC_CONTEXT_TEST_DATA_DIR",
	"TMPDIR",
	"TMP",
	"TEMP",
] as const;

let tmpDir: string;
let dbPath: string;
let savedEnv: Record<string, string | undefined>;

function writeJsonl(path: string, lines: readonly unknown[]): void {
	const body = lines
		.map((line) => (typeof line === "string" ? line : JSON.stringify(line)))
		.join("\n");
	writeFileSync(path, `${body}\n`, "utf8");
}

function basicTranscriptLines(extra: { assistantText?: string } = {}): unknown[] {
	return [
		{
			step_index: 0,
			type: "USER_INPUT",
			created_at: "2026-01-01T00:00:00.000Z",
			content:
				"<USER_REQUEST>Explain the architecture</USER_REQUEST><ADDITIONAL_METADATA>meta</ADDITIONAL_METADATA>",
		},
		{
			step_index: 1,
			type: "PLANNER_RESPONSE",
			created_at: "2026-01-01T00:00:05.000Z",
			model: "gemini-4-carbon-low",
			response: extra.assistantText ?? "Uses SQLite FTS5 for search.",
			input_tokens: 100,
			cache_read_tokens: 20,
			output_tokens: 12,
		},
		{
			step_index: 2,
			type: "USER_INPUT",
			created_at: "2026-01-01T00:00:10.000Z",
			content: "<USER_REQUEST>How are embeddings cached?</USER_REQUEST>",
		},
		{
			step_index: 3,
			type: "PLANNER_RESPONSE",
			created_at: "2026-01-01T00:00:15.000Z",
			model: "gemini-4-carbon-low",
			response: "They are stored per project in the shared database.",
			input_tokens: 140,
			cache_read_tokens: 20,
			output_tokens: 18,
		},
	];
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
	process.env.TMPDIR = tempHome;
	process.env.TMP = tempHome;
	process.env.TEMP = tempHome;
	dbPath = join(tmpDir, "context.db");
});

afterEach(async () => {
	await closeDatabase();
	for (const key of ENV_KEYS) {
		const value = savedEnv[key];
		if (value === undefined) delete process.env[key];
		else process.env[key] = value;
	}
	rmSync(tmpDir, { recursive: true, force: true });
});

describe("cleanAntigravityUserInput", () => {
	test("extracts prose inside USER_REQUEST and strips surrounding metadata", () => {
		const raw =
			"<ADDITIONAL_METADATA>editor: vscode</ADDITIONAL_METADATA>\n" +
			"<USER_REQUEST>\n  Explain the caching design\n</USER_REQUEST>";
		expect(cleanAntigravityUserInput(raw)).toBe("Explain the caching design");
	});

	test("strips ADDITIONAL_METADATA and USER_SETTINGS_CHANGE when no USER_REQUEST wrapper exists", () => {
		const raw = [
			"  Keep the project rules intact  ",
			"<ADDITIONAL_METADATA>ignored</ADDITIONAL_METADATA>",
			'<USER_SETTINGS_CHANGE>{"theme":"dark"}</USER_SETTINGS_CHANGE>',
		].join("\n");
		expect(cleanAntigravityUserInput(raw)).toBe("Keep the project rules intact");
	});

	test("trims plain user input", () => {
		expect(cleanAntigravityUserInput("  plain prompt  \n")).toBe("plain prompt");
	});
});

describe("parseAntigravityTranscript", () => {
	test("parses USER_INPUT, PLANNER_RESPONSE, tool outputs, usage, noise, injected context, and truncated_fields", () => {
		const transcriptPath = join(tmpDir, "transcript.jsonl");
		const fullPath = join(tmpDir, "transcript_full.jsonl");
		const baseLines = [
			{
				step_index: 0,
				type: "USER_INPUT",
				created_at: "2026-01-01T00:00:00.000Z",
				content:
					"<ADDITIONAL_METADATA>meta</ADDITIONAL_METADATA><USER_REQUEST>Explain the architecture</USER_REQUEST>",
			},
			{
				step_index: 1,
				type: "PLANNER_RESPONSE",
				created_at: "2026-01-01T00:00:05.000Z",
				model: "gemini-4-carbon-low",
				response: "Inspecting files",
				input_tokens: 120,
				cache_read_tokens: 30,
				output_tokens: 45,
				tool_calls: [
					{ id: "call-read", name: "read_file", args: { path: "src/index.ts" } },
					{ id: "call-focus", name: "update_focus", args: {} },
					{ id: "call-steps", name: "update_steps", args: {} },
				],
			},
			{
				step_index: 2,
				type: "GENERIC",
				source: "MODEL",
				content: "export const answer = 42;",
			},
			{
				step_index: 3,
				type: "GENERIC",
				source: "MODEL",
				content: "ignored focus payload",
			},
			{
				step_index: 4,
				type: "USER_INPUT",
				content:
					'<USER_INPUT_CONTEXT><magic-context harness="antigravity" slot="m0"><project-memory>- #1 rule</project-memory></magic-context></USER_INPUT_CONTEXT>',
			},
			{
				step_index: 5,
				type: "USER_INPUT",
				content: "<USER_REQUEST>Next question</USER_REQUEST>",
			},
			{
				step_index: 6,
				type: "PLANNER_RESPONSE",
				response: "truncated old response",
				truncated_fields: ["response"],
				input_tokens: 10,
				output_tokens: 5,
			},
		];
		writeJsonl(transcriptPath, baseLines);
		writeJsonl(fullPath, [
			...baseLines.slice(0, 6),
			{
				step_index: 6,
				type: "PLANNER_RESPONSE",
				response: "Full detailed answer from transcript_full",
				model: "gemini-4-carbon-low",
				input_tokens: 10,
				cache_read_tokens: 0,
				output_tokens: 5,
			},
		]);

		const parsed = parseAntigravityTranscript(transcriptPath);
		expect(parsed.maxStepIndex).toBe(6);
		expect(parsed.messages).toHaveLength(4);

		const [user1, assistant1, user2, assistant2] = parsed.messages;
		expect(user1?.role).toBe("user");
		expect(user1?.ordinal).toBe(1);
		expect(user1?.parts).toEqual([{ type: "text", text: "Explain the architecture" }]);

		expect(assistant1?.role).toBe("assistant");
		expect(assistant1?.ordinal).toBe(2);
		const parts = assistant1?.parts as Array<Record<string, unknown>>;
		expect(parts.some((part) => part.type === "text" && part.text === "Inspecting files")).toBe(
			true,
		);
		const toolPart = parts.find((part) => part.type === "tool");
		expect(toolPart).toMatchObject({
			type: "tool",
			tool: "read_file",
			callID: "call-read",
			state: {
				status: "completed",
				input: { path: "src/index.ts" },
				output: "export const answer = 42;",
			},
		});
		expect(parts.some((part) => part.tool === "update_focus")).toBe(false);
		expect(parts.some((part) => part.tool === "update_steps")).toBe(false);

		expect(user2?.parts).toEqual([{ type: "text", text: "Next question" }]);
		expect(assistant2?.parts).toEqual([
			{ type: "text", text: "Full detailed answer from transcript_full" },
		]);
		expect(parsed.lastUsage).toEqual({
			model: "gemini-4-carbon-low",
			inputTokens: 10,
			cacheReadTokens: 0,
			outputTokens: 5,
		});
	});

	test("truncates oversized GENERIC tool output attached to the matching tool call", () => {
		const transcriptPath = join(tmpDir, "truncated-tool.jsonl");
		const hugeOutput = "x".repeat(4_500);
		writeJsonl(transcriptPath, [
			{
				step_index: 0,
				type: "PLANNER_RESPONSE",
				response: "Reading log",
				tool_calls: [{ id: "call-log", name: "read_file", args: { path: "big.log" } }],
			},
			{ step_index: 1, type: "GENERIC", source: "MODEL", content: hugeOutput },
		]);

		const parsed = parseAntigravityTranscript(transcriptPath);
		expect(parsed.messages).toHaveLength(1);
		const toolPart = parsed.messages[0]?.parts.find(
			(part) => (part as { type?: string }).type === "tool",
		) as { state?: { output?: string } } | undefined;
		expect(toolPart?.state?.output?.endsWith("… [truncated]")).toBe(true);
		expect(toolPart?.state?.output?.startsWith("x".repeat(4_000))).toBe(true);
	});

	test("resolves transcripts from explicit path or appDataDir layout and formats messages", () => {
		const appDataDir = join(tmpDir, "agy-app-data");
		const transcriptDir = join(appDataDir, "brain", "conv-123", ".system_generated", "logs");
		mkdirSync(transcriptDir, { recursive: true });
		const transcriptPath = join(transcriptDir, "transcript.jsonl");
		writeJsonl(transcriptPath, basicTranscriptLines());

		expect(resolveTranscriptPath("conv-123", transcriptPath, appDataDir)).toBe(transcriptPath);
		expect(resolveTranscriptPath("conv-123", undefined, appDataDir)).toBe(transcriptPath);
		expect(resolveTranscriptPath("missing-conversation", undefined, appDataDir)).toBeNull();

		const provider = createAntigravityRawMessageProvider("conv-123", undefined, appDataDir);
		const messages = provider.readMessages();
		expect(messages).toHaveLength(4);
		expect(formatRawMessageTranscript(messages[0])).toBe("[1] U: Explain the architecture");
		expect(formatRawMessageTranscript(messages[1])).toBe("[2] A: Uses SQLite FTS5 for search.");
	});
});

describe("indexAntigravityTranscript", () => {
	test("indexes messages incrementally into message_history_fts and is idempotent", async () => {
		const transcriptPath = join(tmpDir, "index-transcript.jsonl");
		const lines = basicTranscriptLines();
		writeJsonl(transcriptPath, lines);

		const db = await openDatabaseAsync({ dbPath });
		expect(db).not.toBeNull();
		if (!db) throw new Error("Expected isolated test database");

		const sessionId = "agy-index-session";
		const first = indexAntigravityTranscript(db, sessionId, transcriptPath);
		expect(first.totalMessages).toBe(4);
		expect(first.indexedCount).toBe(4);
		expect(first.maxStepIndex).toBe(3);
		expect(getLastIndexedOrdinal(db, sessionId)).toBe(4);

		const ftsCount = db
			.prepare("SELECT COUNT(*) AS cnt FROM message_history_fts WHERE session_id = ?")
			.get(sessionId) as { cnt: number };
		expect(ftsCount.cnt).toBe(4);

		const second = indexAntigravityTranscript(db, sessionId, transcriptPath);
		expect(second.totalMessages).toBe(4);
		expect(second.indexedCount).toBe(0);
		expect(getLastIndexedOrdinal(db, sessionId)).toBe(4);

		const appended = [
			...lines,
			{
				step_index: 4,
				type: "USER_INPUT",
				content: "<USER_REQUEST>What about zephyr indexing?</USER_REQUEST>",
			},
			{
				step_index: 5,
				type: "PLANNER_RESPONSE",
				response: "Zephyr indexing uses incremental FTS5 inserts.",
			},
		];
		writeJsonl(transcriptPath, appended);

		const third = indexAntigravityTranscript(db, sessionId, transcriptPath);
		expect(third.totalMessages).toBe(6);
		expect(third.indexedCount).toBe(2);
		expect(third.maxStepIndex).toBe(5);
		expect(getLastIndexedOrdinal(db, sessionId)).toBe(6);
	});
});
