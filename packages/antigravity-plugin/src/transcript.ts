/**
 * Antigravity transcript parser, RawMessageProvider, and incremental FTS indexer.
 *
 * Antigravity writes conversation logs as JSONL at:
 *   `<appDataDir>/brain/<conversationId>/.system_generated/logs/transcript.jsonl`
 *   `<appDataDir>/brain/<conversationId>/.system_generated/logs/transcript_full.jsonl`
 *
 * Each line represents one trajectory step:
 *   - `USER_INPUT`: user turn (may wrap prompt in `<USER_REQUEST>...</USER_REQUEST>`
 *     and include `<ADDITIONAL_METADATA>...</ADDITIONAL_METADATA>`).
 *   - `PLANNER_RESPONSE`: assistant turn with `response` / `content`, `thinking`,
 *     `tool_calls`, `model`, `input_tokens`, `cache_read_tokens`, `output_tokens`.
 *   - `GENERIC` / tool result rows: tool outputs from `MODEL` steps.
 *   - `SYSTEM_MESSAGE` / injected hook steps: synthetic context (skipped from raw
 *     conversation indexing so injected `<project-memory>` doesn't echo back into
 *     search or historian chunks).
 */

import { existsSync, readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import {
	getLastIndexedOrdinal,
	indexMessagesAfterOrdinal,
} from "@magic-context/core/features/magic-context/message-index";
import type { RawMessageProvider } from "@magic-context/core/hooks/magic-context/read-session-chunk";
import {
	compactRole,
	extractTexts,
	extractToolCallSummaries,
} from "@magic-context/core/hooks/magic-context/read-session-formatting";
import type { RawMessage } from "@magic-context/core/hooks/magic-context/read-session-raw";
import type { Database } from "@magic-context/core/shared/sqlite";

export interface AntigravityTranscriptStep {
	step_index?: number;
	source?: string;
	type?: string;
	status?: string;
	created_at?: string;
	content?: string;
	response?: string;
	thinking?: string;
	model?: string;
	input_tokens?: number;
	cache_read_tokens?: number;
	output_tokens?: number;
	tool_calls?: Array<{
		id?: string;
		name?: string;
		args?: Record<string, unknown>;
	}>;
	truncated_fields?: string[];
}

export interface ParsedTranscriptResult {
	messages: RawMessage[];
	maxStepIndex: number;
	lastUsage?: {
		model?: string;
		inputTokens: number;
		cacheReadTokens: number;
		outputTokens: number;
	};
}

const SKIPPED_NOISE_TOOLS = new Set(["update_focus", "update_steps"]);
const MAX_TOOL_OUTPUT_CHARS = 4_000;

/**
 * Strip Antigravity XML wrappers (`<USER_REQUEST>`, `<ADDITIONAL_METADATA>`,
 * `<USER_SETTINGS_CHANGE>`) from USER_INPUT content so indexed text and
 * historian chunks hold clean user prose.
 */
export function cleanAntigravityUserInput(raw: string): string {
	let text = raw;
	const requestMatch = text.match(/<USER_REQUEST>\s*([\s\S]*?)\s*<\/USER_REQUEST>/);
	if (requestMatch) {
		text = requestMatch[1] ?? "";
	} else {
		text = text
			.replace(/<ADDITIONAL_METADATA>[\s\S]*?<\/ADDITIONAL_METADATA>/g, "")
			.replace(/<USER_SETTINGS_CHANGE>[\s\S]*?<\/USER_SETTINGS_CHANGE>/g, "");
	}
	return text.trim();
}

function parseTimestampMs(iso?: string): number | null {
	if (!iso) return null;
	const ms = Date.parse(iso);
	return Number.isFinite(ms) ? ms : null;
}

function parseJsonlLines(filePath: string): string[] {
	if (!filePath || !existsSync(filePath)) return [];
	try {
		return readFileSync(filePath, "utf8")
			.split(/\r?\n/)
			.filter((line) => line.trim().length > 0);
	} catch {
		return [];
	}
}

function resolveFullTranscriptPath(transcriptPath: string): string | null {
	if (!transcriptPath) return null;
	if (transcriptPath.endsWith("transcript_full.jsonl")) return transcriptPath;
	const candidate = join(dirname(transcriptPath), "transcript_full.jsonl");
	return existsSync(candidate) ? candidate : null;
}

function isInjectedMagicContextText(text: string): boolean {
	return (
		text.includes("<magic-context>") ||
		text.includes("<project-memory>") ||
		text.includes("<ctx-search-hint>") ||
		text.includes("<session-history>")
	);
}

/**
 * Parse an Antigravity `transcript.jsonl` (merging full lines from
 * `transcript_full.jsonl` when `truncated_fields` is present) into Magic
 * Context `RawMessage[]` with 1-based contiguous ordinals.
 */
export function parseAntigravityTranscript(transcriptPath: string): ParsedTranscriptResult {
	const lines = parseJsonlLines(transcriptPath);
	if (lines.length === 0) {
		return { messages: [], maxStepIndex: -1 };
	}

	const fullPath = resolveFullTranscriptPath(transcriptPath);
	let fullLines: string[] | null = null;
	const getFullStep = (lineIndex: number): AntigravityTranscriptStep | null => {
		if (!fullPath) return null;
		if (fullLines === null) {
			fullLines = parseJsonlLines(fullPath);
		}
		const raw = fullLines[lineIndex];
		if (!raw) return null;
		try {
			return JSON.parse(raw) as AntigravityTranscriptStep;
		} catch {
			return null;
		}
	};

	const messages: RawMessage[] = [];
	let maxStepIndex = -1;
	let lastUsage: ParsedTranscriptResult["lastUsage"];
	let pendingToolNames: string[] = [];

	for (let i = 0; i < lines.length; i++) {
		let step: AntigravityTranscriptStep;
		try {
			step = JSON.parse(lines[i] ?? "") as AntigravityTranscriptStep;
		} catch {
			continue;
		}

		if (
			Array.isArray(step.truncated_fields) &&
			step.truncated_fields.length > 0 &&
			(step.type === "USER_INPUT" || step.type === "PLANNER_RESPONSE")
		) {
			const full = getFullStep(i);
			if (full) step = full;
		}

		const stepIdx = typeof step.step_index === "number" ? step.step_index : i;
		if (stepIdx > maxStepIndex) maxStepIndex = stepIdx;
		const createdAt = parseTimestampMs(step.created_at);

		if (step.type === "USER_INPUT") {
			const rawContent = typeof step.content === "string" ? step.content : "";
			const cleaned = cleanAntigravityUserInput(rawContent);
			if (!cleaned || isInjectedMagicContextText(cleaned)) continue;
			pendingToolNames = [];
			messages.push({
				id: `agy-step-${stepIdx}`,
				role: "user",
				ordinal: messages.length + 1,
				createdAt,
				parts: [{ type: "text", text: cleaned }],
			});
			continue;
		}

		if (step.type === "PLANNER_RESPONSE") {
			if (
				typeof step.input_tokens === "number" ||
				typeof step.cache_read_tokens === "number" ||
				typeof step.output_tokens === "number"
			) {
				lastUsage = {
					model: step.model,
					inputTokens: step.input_tokens ?? 0,
					cacheReadTokens: step.cache_read_tokens ?? 0,
					outputTokens: step.output_tokens ?? 0,
				};
			}

			const parts: unknown[] = [];
			const visibleText = (
				typeof step.response === "string"
					? step.response
					: typeof step.content === "string"
						? step.content
						: ""
			).trim();
			if (visibleText) {
				parts.push({ type: "text", text: visibleText });
			}

			pendingToolNames = [];
			if (Array.isArray(step.tool_calls)) {
				for (const call of step.tool_calls) {
					const name = typeof call.name === "string" ? call.name : "tool";
					pendingToolNames.push(name);
					if (SKIPPED_NOISE_TOOLS.has(name)) continue;
					parts.push({
						type: "tool",
						tool: name,
						callID: call.id ?? `call-${stepIdx}-${pendingToolNames.length}`,
						state: {
							status: "completed",
							input: call.args ?? {},
							output: "",
						},
					});
				}
			}

			if (parts.length > 0) {
				messages.push({
					id: `agy-step-${stepIdx}`,
					role: "assistant",
					ordinal: messages.length + 1,
					createdAt,
					parts,
				});
			}
			continue;
		}

		// Attach GENERIC tool output onto the matching tool part of the most
		// recent assistant message so historian chunks see tool inputs + outputs.
		if (step.type === "GENERIC" && step.source === "MODEL") {
			const toolName = pendingToolNames.shift();
			if (!toolName || SKIPPED_NOISE_TOOLS.has(toolName)) continue;
			const last = messages[messages.length - 1];
			if (last?.role !== "assistant") continue;
			const rawOutput = typeof step.content === "string" ? step.content : "";
			const trimmedOutput =
				rawOutput.length > MAX_TOOL_OUTPUT_CHARS
					? `${rawOutput.slice(0, MAX_TOOL_OUTPUT_CHARS)}… [truncated]`
					: rawOutput;
			const targetPart = last.parts.find((part) => {
				if (!part || typeof part !== "object") return false;
				const rec = part as Record<string, unknown>;
				const state = rec.state as Record<string, unknown> | undefined;
				return rec.type === "tool" && rec.tool === toolName && state && state.output === "";
			}) as { state?: { output: string } } | undefined;
			if (targetPart?.state) {
				targetPart.state.output = trimmedOutput;
			}
		}
	}

	return { messages, maxStepIndex, lastUsage };
}

/**
 * Resolve a transcript path for an Antigravity conversation ID from either an
 * explicit path or the standard Antigravity appDataDir layout.
 */
export function resolveTranscriptPath(
	conversationId: string,
	explicitTranscriptPath?: string,
	appDataDir?: string,
): string | null {
	if (explicitTranscriptPath && existsSync(explicitTranscriptPath)) {
		return explicitTranscriptPath;
	}
	const roots: string[] = [];
	if (appDataDir) roots.push(appDataDir);
	const home = process.env.HOME ?? process.env.USERPROFILE ?? "";
	if (home) {
		roots.push(
			join(home, ".gemini", "antigravity"),
			join(home, ".gemini", "antigravity-cli"),
			join(home, ".gemini", "antigravity-ide"),
		);
	}
	for (const root of roots) {
		const candidate = join(
			root,
			"brain",
			conversationId,
			".system_generated",
			"logs",
			"transcript.jsonl",
		);
		if (existsSync(candidate)) return candidate;
	}
	return null;
}

/**
 * Create a `@magic-context/core` `RawMessageProvider` backed by Antigravity's
 * JSONL transcripts so `readSessionChunk`, `ctx_expand`, and the Historian
 * work natively on Antigravity conversations.
 */
export function createAntigravityRawMessageProvider(
	conversationId: string,
	explicitTranscriptPath?: string,
	appDataDir?: string,
): RawMessageProvider {
	return {
		readMessages(): RawMessage[] {
			const path = resolveTranscriptPath(conversationId, explicitTranscriptPath, appDataDir);
			if (!path) return [];
			return parseAntigravityTranscript(path).messages;
		},
	};
}

/**
 * Format a `RawMessage` into Magic Context's compact `[N] U:/A:` transcript line
 * used by Historian chunks and `ctx_expand`.
 */
export function formatRawMessageTranscript(message: RawMessage): string {
	const role = compactRole(message.role);
	const texts = extractTexts(message.parts).filter((t) => t.trim().length > 0);
	const toolSummaries = extractToolCallSummaries(message.parts);
	const bodyParts: string[] = [];
	if (texts.length > 0) bodyParts.push(texts.join("\n"));
	if (toolSummaries.length > 0) bodyParts.push(toolSummaries.join("\n"));
	const body = bodyParts.join("\n").trim() || "(no text content)";
	return `[${message.ordinal}] ${role}: ${body}`;
}

/**
 * Incrementally index new Antigravity transcript messages into Magic Context's
 * shared `message_history_fts` / `message_history_index` tables so `ctx_search`
 * works across Antigravity, OpenCode, and Pi sessions.
 */
export function indexAntigravityTranscript(
	db: Database,
	sessionId: string,
	transcriptPath: string,
): { indexedCount: number; totalMessages: number; maxStepIndex: number } {
	const parsed = parseAntigravityTranscript(transcriptPath);
	if (parsed.messages.length === 0) {
		return { indexedCount: 0, totalMessages: 0, maxStepIndex: parsed.maxStepIndex };
	}

	const lastIndexed = getLastIndexedOrdinal(db, sessionId);
	if (parsed.messages.length <= lastIndexed) {
		return {
			indexedCount: 0,
			totalMessages: parsed.messages.length,
			maxStepIndex: parsed.maxStepIndex,
		};
	}

	const slice = parsed.messages.slice(lastIndexed);
	const indexedCount = indexMessagesAfterOrdinal(
		db,
		sessionId,
		slice,
		lastIndexed,
		parsed.messages.length,
	);
	return {
		indexedCount,
		totalMessages: parsed.messages.length,
		maxStepIndex: parsed.maxStepIndex,
	};
}
