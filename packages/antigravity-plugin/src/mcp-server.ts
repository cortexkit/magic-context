#!/usr/bin/env bun
/**
 * Magic Context Stdio MCP Server for Google Antigravity.
 *
 * Implements JSON-RPC 2.0 over stdin/stdout (MCP protocol 2024-11-05 / 2025-03-26)
 * exposing Magic Context's full memory, search, notes, history expansion,
 * status, historian, and dreamer tools directly over the shared CortexKit
 * SQLite database (`~/.local/share/cortexkit/magic-context/context.db`).
 *
 * All diagnostic logging goes to the Magic Context log file or stderr — NEVER
 * stdout, which is strictly reserved for JSON-RPC frames.
 */

import { existsSync, readFileSync } from "node:fs";
import { delimiter, dirname, join } from "node:path";
import * as readline from "node:readline";
import { fileURLToPath } from "node:url";
import { getCompartments } from "@magic-context/core/features/magic-context/compartment-storage";
import {
	archiveMemory,
	CATEGORY_PRIORITY,
	embedTextForProject,
	getMemoriesByIds,
	getMemoriesByProject,
	getMemoryByHash,
	getMemoryById,
	getProjectEmbeddingSnapshot,
	insertMemoryIdempotent,
	invalidateMemory,
	type Memory,
	type MemoryCategory,
	saveEmbeddingIfHashMatches,
	supersededMemory,
	updateMemorySeenCount,
} from "@magic-context/core/features/magic-context/memory";
import { withQueryEmbeddingDeadline } from "@magic-context/core/features/magic-context/memory/embedding-query-deadline";
import { computeNormalizedHash } from "@magic-context/core/features/magic-context/memory/normalize-hash";
import { describeUnresolvedProjectIdentity } from "@magic-context/core/features/magic-context/memory/project-identity";
import { getLastIndexedOrdinal } from "@magic-context/core/features/magic-context/message-index";
import {
	createUnifiedSearchDiagnostics,
	formatSearchResults,
	parseIdShapedQuery,
	resolveMemoriesByIdsForSearch,
	type UnifiedSearchResult,
	unifiedSearch,
} from "@magic-context/core/features/magic-context/search";
import {
	compileSurfaceCondition,
	conditionCompileReplySuffix,
	conditionCompileStorageFields,
} from "@magic-context/core/features/magic-context/smart-notes/condition-compiler";
import {
	addNote,
	dismissNotes,
	getNotes,
	getPendingSmartNotes,
	getReadySmartNotes,
	getSessionNotes,
	type Note,
	queueMemoryMutation,
	updateNote,
} from "@magic-context/core/features/magic-context/storage";
import {
	getDatabasePath,
	getPersistedSchemaVersion,
	LATEST_SUPPORTED_VERSION,
} from "@magic-context/core/features/magic-context/storage-db";
import { getActivePrimers } from "@magic-context/core/features/magic-context/storage-primers";
import { log } from "@magic-context/core/shared/logger";
import {
	resolveDreamerTaskModel,
	resolveHistorianModel,
} from "@magic-context/core/shared/model-resolution";
import {
	parseSearchDateRange,
	SearchDateRangeError,
} from "@magic-context/core/tools/ctx-search/date-range";
import { runAntigravityDreamTask } from "./dreamer-runner";
import { runAntigravityHistorian } from "./historian-worker";
import { type ActiveSessionPointer, readActiveSessionPointer } from "./hook-state";
import {
	buildPanelSnapshot,
	formatPanelSnapshotSummary,
	listRecentAntigravitySessions,
	type PanelSearchHit,
	type PanelSnapshot,
} from "./panel-data";
import {
	type AntigravityRuntime,
	bootAntigravityRuntime,
	shutdownAntigravityRuntime,
} from "./runtime";
import {
	formatRawMessageTranscript,
	parseAntigravityTranscript,
	resolveTranscriptPath,
} from "./transcript";

const SERVER_NAME = "magic-context";
const SERVER_VERSION = "0.49.169";
const SIDEBAR_URI = "ui://magic-context/sidebar.html";
const SIDEBAR_MIME_TYPE = "text/html;profile=mcp-app";
const VALID_CATEGORIES = new Set<string>(CATEGORY_PRIORITY);
const VALID_SOURCES = new Set(["memory", "message", "git_commit", "primer", "note"] as const);
const PANEL_ACTIONS = new Set<string>([
	"search",
	"historian_wrapup",
	"historian_recomp",
	"dream_verify",
	"dream_curate",
	"dismiss_note",
]);

interface JsonRpcRequest {
	jsonrpc?: string;
	id?: string | number | null;
	method: string;
	params?: Record<string, unknown>;
}

interface McpToolDefinition {
	name: string;
	description: string;
	inputSchema: Record<string, unknown>;
	_meta?: Record<string, unknown>;
}

interface McpContentBlock {
	type: "text";
	text: string;
}

export interface McpToolCallResult {
	content: McpContentBlock[];
	structuredContent?: Record<string, unknown>;
	isError?: boolean;
}

export const MCP_TOOLS: McpToolDefinition[] = [
	{
		name: "ctx_memory",
		description:
			"Write, read, list, update, or archive durable cross-session project memories shared across Antigravity, OpenCode, and Pi.",
		inputSchema: {
			type: "object",
			properties: {
				action: {
					type: "string",
					enum: ["write", "get", "list", "update", "delete", "archive"],
					description: "Operation to perform on project memory.",
				},
				category: {
					type: "string",
					enum: [...CATEGORY_PRIORITY],
					description: "Memory category (required for write).",
				},
				content: {
					type: "string",
					description: "Concise, self-contained fact text (required for write/update).",
				},
				id: {
					type: "integer",
					description: "Single memory ID (for update/delete/archive).",
				},
				ids: {
					type: "array",
					items: { type: "integer" },
					description: "List of memory IDs (for get).",
				},
				limit: {
					type: "integer",
					description: "Max memories to return for list (default 25).",
				},
				directory: {
					type: "string",
					description: "Optional project directory path (defaults to active workspace).",
				},
				session_id: {
					type: "string",
					description: "Optional conversation/session ID.",
				},
			},
			required: ["action"],
		},
	},
	{
		name: "ctx_search",
		description:
			"Unified semantic + full-text search across project memories, past conversations (Antigravity, OpenCode, Pi), git commits, primers, and notes.",
		inputSchema: {
			type: "object",
			properties: {
				query: {
					type: "string",
					description: "Natural-language question or exact terms / memory IDs to look up.",
				},
				limit: {
					type: "integer",
					description: "Maximum results to return (default 10).",
				},
				from: {
					type: "string",
					description: "Earliest date YYYY-MM-DD (inclusive).",
				},
				to: {
					type: "string",
					description: "Latest date YYYY-MM-DD (inclusive).",
				},
				sources: {
					type: "array",
					items: {
						type: "string",
						enum: ["memory", "message", "git_commit", "primer", "note"],
					},
					description: "Restrict search to specific sources (omit for all).",
				},
				directory: {
					type: "string",
					description: "Optional project directory path.",
				},
				session_id: {
					type: "string",
					description: "Optional conversation/session ID.",
				},
			},
			required: ["query"],
		},
	},
	{
		name: "ctx_note",
		description:
			"Manage deferred intentions (session notes) and dreamer-evaluated smart notes with a surface_condition.",
		inputSchema: {
			type: "object",
			properties: {
				action: {
					type: "string",
					enum: ["write", "read", "update", "dismiss"],
					description: "Operation to perform on notes.",
				},
				content: {
					type: "string",
					description: "Note text (first line title under 80 chars, then detail).",
				},
				surface_condition: {
					type: "string",
					description: "Condition evaluated by the dreamer to surface a smart note.",
				},
				filter: {
					type: "string",
					enum: ["all", "active", "pending", "ready", "dismissed"],
					description: "Read filter.",
				},
				note_ids: {
					type: "array",
					items: { type: "integer" },
					description: "Note IDs for read/update/dismiss.",
				},
				limit: {
					type: "integer",
					description: "Max notes returned by read (default 25).",
				},
				directory: {
					type: "string",
					description: "Optional project directory path.",
				},
				session_id: {
					type: "string",
					description: "Optional conversation/session ID.",
				},
			},
			required: ["action"],
		},
	},
	{
		name: "ctx_expand",
		description:
			"Recover original transcript messages from an Antigravity conversation by message ordinal or inclusive start..end range.",
		inputSchema: {
			type: "object",
			properties: {
				message: {
					type: "integer",
					description: "Single 1-based message ordinal to expand.",
				},
				start: {
					type: "integer",
					description: "First 1-based message ordinal of range.",
				},
				end: {
					type: "integer",
					description: "Last 1-based message ordinal of range (inclusive).",
				},
				session_id: {
					type: "string",
					description: "Conversation/session ID (defaults to active conversation).",
				},
				transcript_path: {
					type: "string",
					description: "Optional explicit transcript.jsonl path.",
				},
			},
		},
	},
	{
		name: "ctx_status",
		description:
			"Show Magic Context status for the current project and session: database path, schema version, memory counts, compartments, indexed messages, notes, historian & dreamer config, and embedding provider.",
		inputSchema: {
			type: "object",
			properties: {
				directory: {
					type: "string",
					description: "Optional project directory path.",
				},
				session_id: {
					type: "string",
					description: "Optional conversation/session ID.",
				},
			},
		},
	},
	{
		name: "ctx_historian",
		description:
			"Run the Magic Context Historian on demand to compartmentalize older conversation turns and promote durable facts to project memory (or run extraction-free recomp / wrapup).",
		inputSchema: {
			type: "object",
			properties: {
				mode: {
					type: "string",
					enum: ["run", "recomp", "wrapup"],
					description: "Historian mode: run (default), recomp (extraction-free), or wrapup.",
				},
				keep_tail: {
					type: "integer",
					description: "Number of newest messages to keep raw (default 4).",
				},
				force: {
					type: "boolean",
					description: "Run even if fewer than minimum unsummarized messages exist.",
				},
				directory: {
					type: "string",
					description: "Optional project directory path.",
				},
				session_id: {
					type: "string",
					description: "Conversation/session ID.",
				},
				transcript_path: {
					type: "string",
					description: "Optional explicit transcript.jsonl path.",
				},
			},
		},
	},
	{
		name: "ctx_dream",
		description:
			"Run a Magic Context Dreamer maintenance task on demand (verify, curate, classify-memories, map-memories, retrospective, maintain-docs, promote-primers, refresh-primers, evaluate-smart-notes, review-user-memories).",
		inputSchema: {
			type: "object",
			properties: {
				task: {
					type: "string",
					description: "Dreamer task name (default: verify).",
				},
				directory: {
					type: "string",
					description: "Optional project directory path.",
				},
				session_id: {
					type: "string",
					description: "Optional conversation/session ID.",
				},
			},
		},
	},
	{
		name: "ctx_panel",
		description:
			"Open or refresh the Magic Context side-pane context summary showing token usage breakdown, historian/compartments, memories, notes, dreamer status, recent sessions, and quick search.",
		inputSchema: {
			type: "object",
			properties: {
				directory: {
					type: "string",
					description: "Optional project directory path.",
				},
				session_id: {
					type: "string",
					description: "Optional conversation/session ID.",
				},
				transcript_path: {
					type: "string",
					description: "Optional explicit transcript.jsonl path.",
				},
			},
		},
		_meta: {
			ui: {
				resourceUri: SIDEBAR_URI,
			},
			"com.google.antigravity/ui": {
				entrypoints: [
					{ type: "aux_pane", title: "Magic Context" },
					{ type: "global", title: "Magic Context" },
				],
			},
		},
	},
	{
		name: "ctx_panel_data",
		description:
			"Fetch the latest Magic Context panel snapshot for the sidebar UI (tokens, memories, compartments, notes, historian/dreamer status, sessions).",
		inputSchema: {
			type: "object",
			properties: {
				directory: {
					type: "string",
					description: "Optional project directory path.",
				},
				session_id: {
					type: "string",
					description: "Optional conversation/session ID.",
				},
				transcript_path: {
					type: "string",
					description: "Optional explicit transcript.jsonl path.",
				},
			},
		},
		_meta: {
			ui: {
				visibility: ["app"],
			},
		},
	},
	{
		name: "ctx_panel_action",
		description:
			"Run a sidebar action for Magic Context: quick search, historian wrapup/recomp, dreamer verify/curate, or dismiss a note.",
		inputSchema: {
			type: "object",
			properties: {
				action: {
					type: "string",
					enum: [
						"search",
						"historian_wrapup",
						"historian_recomp",
						"dream_verify",
						"dream_curate",
						"dismiss_note",
					],
					description: "Panel action to perform.",
				},
				query: {
					type: "string",
					description: "Search query (required for action=search).",
				},
				note_id: {
					type: "integer",
					description: "Note ID to dismiss (required for action=dismiss_note).",
				},
				directory: {
					type: "string",
					description: "Optional project directory path.",
				},
				session_id: {
					type: "string",
					description: "Optional conversation/session ID.",
				},
				transcript_path: {
					type: "string",
					description: "Optional explicit transcript.jsonl path.",
				},
			},
			required: ["action"],
		},
		_meta: {
			ui: {
				visibility: ["app"],
			},
		},
	},
];

function formatMemoryTable(memories: Memory[]): string {
	if (memories.length === 0) return "No memories found.";
	const lines = memories.map(
		(m) =>
			`#${m.id} [${m.category}] (${m.status}, verify=${m.verificationStatus}): ${m.content.replace(/\s+/g, " ").trim()}`,
	);
	return `Found ${memories.length} ${memories.length === 1 ? "memory" : "memories"}:\n${lines.join("\n")}`;
}

function formatNotesList(notes: Note[]): string {
	if (notes.length === 0) return "No notes found.";
	return notes
		.map((n) => {
			const cond = n.surfaceCondition ? ` [condition: ${n.surfaceCondition}]` : "";
			return `#${n.id} (${n.type}/${n.status})${cond}: ${n.content}`;
		})
		.join("\n");
}

const POINTER_AWARE_TOOLS = new Set<string>([
	"ctx_panel",
	"ctx_panel_data",
	"ctx_panel_action",
	"ctx_status",
	"ctx_expand",
]);

function resolveTranscriptPathWithEnvRoots(sessionId: string): string | null {
	const direct = resolveTranscriptPath(sessionId);
	if (direct) return direct;
	const envRoots = process.env.MC_AGY_BRAIN_ROOTS?.trim();
	if (!envRoots) return null;
	for (const root of envRoots.split(delimiter)) {
		const trimmedRoot = root.trim();
		if (!trimmedRoot) continue;
		const txPath = join(trimmedRoot, sessionId, ".system_generated", "logs", "transcript.jsonl");
		if (existsSync(txPath)) return txPath;
		const fullPath = join(
			trimmedRoot,
			sessionId,
			".system_generated",
			"logs",
			"transcript_full.jsonl",
		);
		if (existsSync(fullPath)) return fullPath;
	}
	return null;
}

interface ResolvedToolContext {
	directory: string;
	sessionId: string;
	transcriptPath: string | undefined;
	pointer: ActiveSessionPointer | null;
}

function resolveToolContext(
	name: string,
	args: Record<string, unknown>,
	fallbackDir: string,
): ResolvedToolContext {
	const explicitDir = typeof args.directory === "string" ? args.directory.trim() : "";
	const explicitSession = typeof args.session_id === "string" ? args.session_id.trim() : "";
	const envSession = process.env.ANTIGRAVITY_CONVERSATION_ID?.trim() ?? "";
	const explicitTranscript =
		typeof args.transcript_path === "string" ? args.transcript_path.trim() : "";
	const pointerAware = POINTER_AWARE_TOOLS.has(name);
	const pointer = pointerAware ? readActiveSessionPointer() : null;

	let sessionId = explicitSession || envSession;
	let usedRecentFallback = false;
	if (!sessionId && pointerAware && pointer?.conversationId) {
		sessionId = pointer.conversationId;
	}
	if (!sessionId && (name === "ctx_panel" || name === "ctx_panel_data")) {
		const recent = listRecentAntigravitySessions({ limit: 1 })[0];
		if (recent) {
			sessionId = recent.id;
			usedRecentFallback = true;
		}
	}
	if (!sessionId) {
		sessionId = "antigravity-mcp-default";
	}

	let transcriptPath: string | undefined = explicitTranscript || undefined;
	if (
		!transcriptPath &&
		pointerAware &&
		pointer?.transcriptPath &&
		pointer.conversationId === sessionId
	) {
		transcriptPath = pointer.transcriptPath;
	}
	if (!transcriptPath && usedRecentFallback) {
		transcriptPath = resolveTranscriptPathWithEnvRoots(sessionId) ?? undefined;
	}

	let directory = explicitDir;
	if (!directory && pointerAware && pointer?.cwd) {
		directory = pointer.cwd;
	}
	if (!directory) {
		directory = fallbackDir;
	}

	return { directory, sessionId, transcriptPath, pointer };
}

function resolveSidebarHtmlPath(): string {
	const override = process.env.MC_SIDEBAR_HTML?.trim();
	if (override) return override;
	return join(dirname(fileURLToPath(import.meta.url)), "sidebar.html");
}

function readSidebarHtml(): string {
	const htmlPath = resolveSidebarHtmlPath();
	if (!existsSync(htmlPath)) {
		throw new Error(
			`Magic Context sidebar HTML not found at ${htmlPath}. Run the package build or set MC_SIDEBAR_HTML.`,
		);
	}
	const html = readFileSync(htmlPath, "utf8");
	if (!html.trim()) {
		throw new Error(`Magic Context sidebar HTML at ${htmlPath} is empty.`);
	}
	return html;
}

function truncateText(text: string, maxLen: number): string {
	const clean = text.replace(/\s+/g, " ").trim();
	return clean.length > maxLen ? `${clean.slice(0, maxLen - 1)}…` : clean;
}

function formatPanelSearchHit(result: UnifiedSearchResult): PanelSearchHit {
	const score = result.relevanceScore ?? result.score;
	switch (result.source) {
		case "memory":
			return {
				source: "memory",
				title: `#${result.memoryId} · ${result.category}`,
				snippet: truncateText(result.content, 240),
				score,
			};
		case "message":
			return {
				source: "message",
				title: `Message #${result.messageOrdinal} (${result.role})`,
				snippet: truncateText(result.content, 240),
				score,
			};
		case "compartment":
			return {
				source: "compartment",
				title: `Compartment #${result.compartmentId}: ${result.title}`,
				snippet: truncateText(result.content, 240),
				score,
			};
		case "git_commit":
			return {
				source: "git_commit",
				title: `${result.shortSha} · ${result.content.split("\n")[0] ?? ""}`,
				snippet: truncateText(result.content, 240),
				score,
			};
		case "primer":
			return {
				source: "primer",
				title: result.question,
				snippet: truncateText(result.content, 240),
				score,
			};
		case "note":
			return {
				source: "note",
				title: `Note #${result.noteId} (${result.status})`,
				snippet: truncateText(result.content, 240),
				score,
			};
	}
}

async function executeCoreTool(
	name: string,
	rawArgs: Record<string, unknown>,
	options: { defaultDir?: string; dbPath?: string } = {},
): Promise<string | McpToolCallResult> {
	const {
		directory,
		sessionId,
		transcriptPath: contextTranscriptPath,
	} = resolveToolContext(name, rawArgs, options.defaultDir ?? process.cwd());
	const panelAction = name === "ctx_panel_action" ? String(rawArgs.action ?? "").trim() : "";

	const runtime: AntigravityRuntime | null = await bootAntigravityRuntime({
		projectDir: directory,
		sessionId,
		registerEmbeddings:
			name === "ctx_search" ||
			name === "ctx_memory" ||
			name === "ctx_historian" ||
			(name === "ctx_panel_action" && panelAction === "search"),
		dbPath: options.dbPath,
	});
	if (!runtime) {
		return "Error: Magic Context database could not be opened. Check ~/.local/share/cortexkit/magic-context/context.db.";
	}

	const { db, config, projectIdentity } = runtime;

	if (name === "ctx_expand") {
		const transcriptPath = resolveTranscriptPath(
			sessionId,
			contextTranscriptPath ??
				(typeof rawArgs.transcript_path === "string" ? rawArgs.transcript_path : undefined),
		);
		if (!transcriptPath) {
			return `Error: Could not find Antigravity transcript for session "${sessionId}". Pass transcript_path or session_id explicitly.`;
		}
		const parsed = parseAntigravityTranscript(transcriptPath);
		if (parsed.messages.length === 0) {
			return "Transcript contains no messages yet.";
		}
		const single = typeof rawArgs.message === "number" ? Math.floor(rawArgs.message) : undefined;
		const start = single ?? (typeof rawArgs.start === "number" ? Math.floor(rawArgs.start) : 1);
		const end =
			single ??
			(typeof rawArgs.end === "number"
				? Math.floor(rawArgs.end)
				: Math.min(start + 9, parsed.messages.length));
		const slice = parsed.messages.filter((m) => m.ordinal >= start && m.ordinal <= end);
		if (slice.length === 0) {
			return `No messages in range ${start}-${end} (transcript has ${parsed.messages.length} messages).`;
		}
		return slice.map((m) => formatRawMessageTranscript(m)).join("\n\n");
	}

	if (!projectIdentity) {
		return `Error: Could not resolve project identity for ${directory}: ${describeUnresolvedProjectIdentity(directory)}`;
	}

	if (name === "ctx_panel" || name === "ctx_panel_data") {
		const transcriptPath = resolveTranscriptPath(
			sessionId,
			contextTranscriptPath ??
				(typeof rawArgs.transcript_path === "string" ? rawArgs.transcript_path : undefined),
		);
		const snapshot: PanelSnapshot = buildPanelSnapshot({
			db,
			config,
			detailedConfig: runtime.detailedConfig,
			projectDir: directory,
			projectIdentity,
			sessionId,
			transcriptPath,
			version: SERVER_VERSION,
		});
		const summary = formatPanelSnapshotSummary(snapshot);
		return {
			content: [{ type: "text", text: summary }],
			structuredContent: { ...snapshot },
		};
	}

	if (name === "ctx_panel_action") {
		const action = String(rawArgs.action ?? "").trim();
		const panelTranscriptPath = resolveTranscriptPath(
			sessionId,
			contextTranscriptPath ??
				(typeof rawArgs.transcript_path === "string" ? rawArgs.transcript_path : undefined),
		);
		let ok = false;
		let message = "";
		let results: PanelSearchHit[] | undefined;

		if (!PANEL_ACTIONS.has(action)) {
			message = `Error: Unknown panel action "${action}".`;
		} else if (action === "search") {
			const query = String(rawArgs.query ?? "").trim();
			if (!query) {
				message = "Error: 'query' is required for search.";
			} else {
				const searchLimit = 8;
				const diagnostics = createUnifiedSearchDiagnostics();
				const embeddingSnapshot = getProjectEmbeddingSnapshot(projectIdentity);
				const memoryEnabled = embeddingSnapshot?.features.memoryEnabled ?? config.memory.enabled;
				const embeddingEnabled = embeddingSnapshot
					? embeddingSnapshot.historyEnabled
					: config.embedding.provider !== "off";
				const gitCommitsEnabled =
					embeddingSnapshot?.gitCommitEnabled ?? config.memory.git_commit_indexing.enabled;

				let hits: UnifiedSearchResult[] | null = null;
				const idShape = parseIdShapedQuery(query);
				if (idShape && memoryEnabled) {
					const idResults = resolveMemoriesByIdsForSearch({
						db,
						projectPath: projectIdentity,
						ids: idShape,
						limit: Math.max(searchLimit, idShape.length),
						visibleMemoryIds: new Set(),
						diagnostics,
					});
					if (idResults !== null) hits = idResults;
				}
				if (hits === null) {
					hits = await unifiedSearch(db, sessionId, projectIdentity, query, {
						limit: searchLimit,
						memoryEnabled,
						embeddingEnabled,
						gitCommitsEnabled,
						diagnostics,
						embedQuery: (text, signal) =>
							withQueryEmbeddingDeadline(
								(embSignal) => embedTextForProject(projectIdentity, text, embSignal, "query"),
								signal,
							),
					});
				}
				results = hits.map(formatPanelSearchHit);
				ok = true;
				message =
					results.length === 0
						? `No results found for "${query}".`
						: `Found ${results.length} result${results.length === 1 ? "" : "s"} for "${query}".`;
			}
		} else if (action === "historian_wrapup" || action === "historian_recomp") {
			if (!panelTranscriptPath) {
				message = `Error: Transcript not found for session "${sessionId}". Pass transcript_path or session_id.`;
			} else {
				const histResult = await runAntigravityHistorian({
					db,
					sessionId,
					projectIdentity,
					projectDir: directory,
					transcriptPath: panelTranscriptPath,
					config,
					extractionFree: action === "historian_recomp",
					keepTailMessages: action === "historian_wrapup" ? 2 : undefined,
					force: true,
				});
				if (!histResult.ok) {
					message = `Historian failed: ${histResult.reason ?? "unknown error"}`;
				} else if (histResult.skipped) {
					ok = true;
					message = `Historian skipped: ${histResult.reason ?? "no eligible range"}`;
				} else {
					ok = true;
					message = `Historian complete (messages ${histResult.range?.start}-${histResult.range?.end}): added ${histResult.compartmentsAdded} compartment(s), promoted ${histResult.factsPromoted} fact(s) to project memory.`;
				}
			}
		} else if (action === "dream_verify" || action === "dream_curate") {
			const task = action === "dream_curate" ? "curate" : "verify";
			const dreamResult = await runAntigravityDreamTask({
				db,
				projectIdentity,
				projectDir: directory,
				sessionId,
				config,
				task,
			});
			if (!dreamResult.ok) {
				message = `Dreamer(${dreamResult.task}) failed: ${dreamResult.error ?? "unknown error"}`;
			} else {
				ok = true;
				const summary = dreamResult.summary.trim();
				message = `Dreamer(${dreamResult.task}) completed on ${dreamResult.model ?? "configured model"}${summary ? `: ${truncateText(summary, 2000)}` : "."}`;
			}
		} else if (action === "dismiss_note") {
			const noteId = typeof rawArgs.note_id === "number" ? Math.floor(rawArgs.note_id) : Number.NaN;
			if (!Number.isInteger(noteId) || noteId < 1) {
				message = "Error: valid integer 'note_id' required for dismiss_note.";
			} else {
				const dismissed = dismissNotes(db, [noteId], {
					sessionId,
					projectPath: projectIdentity,
				});
				const outcome = dismissed[0]?.outcome ?? "not_found";
				ok = outcome === "dismissed";
				message =
					outcome === "dismissed"
						? `Dismissed note #${noteId}.`
						: `Note #${noteId} could not be dismissed (${outcome.replace("_", " ")}).`;
			}
		}

		const snapshotAfter = buildPanelSnapshot({
			db,
			config,
			detailedConfig: runtime.detailedConfig,
			projectDir: directory,
			projectIdentity,
			sessionId,
			transcriptPath: panelTranscriptPath,
			version: SERVER_VERSION,
		});
		const structuredContent: Record<string, unknown> = {
			ok,
			action,
			message,
			...(results !== undefined ? { results } : {}),
			snapshot: snapshotAfter,
		};
		return {
			content: [{ type: "text", text: message }],
			structuredContent,
		};
	}

	if (name === "ctx_memory") {
		const action = String(rawArgs.action ?? "").trim();
		if (action === "list") {
			const limit =
				typeof rawArgs.limit === "number" && Number.isFinite(rawArgs.limit)
					? Math.max(1, Math.min(100, Math.floor(rawArgs.limit)))
					: 25;
			const category = typeof rawArgs.category === "string" ? rawArgs.category.trim() : undefined;
			const memories = getMemoriesByProject(db, projectIdentity)
				.filter(
					(m) =>
						(m.status === "active" || m.status === "permanent") &&
						(!category || m.category === category),
				)
				.slice(0, limit);
			return formatMemoryTable(memories);
		}

		if (action === "get") {
			const ids = Array.isArray(rawArgs.ids)
				? rawArgs.ids.filter((n): n is number => typeof n === "number" && Number.isInteger(n))
				: typeof rawArgs.id === "number"
					? [Math.floor(rawArgs.id)]
					: [];
			if (ids.length === 0) return "Error: Provide 'ids' (or 'id') for action='get'.";
			const found = getMemoriesByIds(db, ids).filter((m) => m.projectPath === projectIdentity);
			return formatMemoryTable(found);
		}

		if (action === "write") {
			const category = String(rawArgs.category ?? "").trim();
			const content = String(rawArgs.content ?? "").trim();
			if (!VALID_CATEGORIES.has(category)) {
				return `Error: Invalid category "${category}". Use one of: ${CATEGORY_PRIORITY.join(", ")}.`;
			}
			if (!content) return "Error: 'content' is required for write.";

			const normalizedHash = computeNormalizedHash(content);
			const existing = getMemoryByHash(
				db,
				projectIdentity,
				category as MemoryCategory,
				normalizedHash,
			);
			if (existing && (existing.status === "active" || existing.status === "permanent")) {
				updateMemorySeenCount(db, existing.id);
				return `Memory already exists as #${existing.id} [${existing.category}] (seen_count incremented).`;
			}

			const { memory: inserted } = insertMemoryIdempotent(db, {
				projectPath: projectIdentity,
				category: category as MemoryCategory,
				content,
				sourceSessionId: sessionId,
			});

			try {
				const embedded = await embedTextForProject(projectIdentity, content, undefined, "passage");
				if (embedded) {
					saveEmbeddingIfHashMatches(
						db,
						inserted.id,
						embedded.vector,
						embedded.modelId,
						normalizedHash,
					);
				}
			} catch {
				// Best-effort embedding; memory is already persisted and FTS-indexed.
			}

			return `Saved memory #${inserted.id} [${inserted.category}]: ${inserted.content}`;
		}

		if (action === "update") {
			const id = typeof rawArgs.id === "number" ? Math.floor(rawArgs.id) : NaN;
			const content = String(rawArgs.content ?? "").trim();
			if (!Number.isInteger(id) || id < 1) return "Error: valid integer 'id' required for update.";
			if (!content) return "Error: 'content' required for update.";
			const existing = getMemoryById(db, id);
			if (!existing || existing.projectPath !== projectIdentity) {
				return `Error: Memory #${id} not found in this project.`;
			}
			const category =
				typeof rawArgs.category === "string" && VALID_CATEGORIES.has(rawArgs.category.trim())
					? (rawArgs.category.trim() as MemoryCategory)
					: existing.category;
			const normalizedHash = computeNormalizedHash(content);
			const { memory: replacement } = insertMemoryIdempotent(db, {
				projectPath: projectIdentity,
				category,
				content,
				sourceSessionId: sessionId,
			});
			supersededMemory(db, existing.id, replacement.id);
			invalidateMemory(projectIdentity, existing.id);
			queueMemoryMutation(db, {
				projectPath: projectIdentity,
				mutationType: "superseded",
				targetMemoryId: existing.id,
				supersededById: replacement.id,
			});
			try {
				const embedded = await embedTextForProject(projectIdentity, content, undefined, "passage");
				if (embedded) {
					saveEmbeddingIfHashMatches(
						db,
						replacement.id,
						embedded.vector,
						embedded.modelId,
						normalizedHash,
					);
				}
			} catch {
				// best effort
			}
			return `Updated memory #${existing.id} → superseded by #${replacement.id} [${replacement.category}]: ${replacement.content}`;
		}

		if (action === "delete" || action === "archive") {
			const id = typeof rawArgs.id === "number" ? Math.floor(rawArgs.id) : NaN;
			if (!Number.isInteger(id) || id < 1)
				return "Error: valid integer 'id' required for delete/archive.";
			const existing = getMemoryById(db, id);
			if (!existing || existing.projectPath !== projectIdentity) {
				return `Error: Memory #${id} not found in this project.`;
			}
			archiveMemory(db, existing.id);
			invalidateMemory(projectIdentity, existing.id);
			queueMemoryMutation(db, {
				projectPath: projectIdentity,
				mutationType: "archive",
				targetMemoryId: existing.id,
			});
			return `Archived memory #${existing.id} [${existing.category}].`;
		}

		return `Error: Unknown ctx_memory action "${action}".`;
	}

	if (name === "ctx_search") {
		const query = String(rawArgs.query ?? "").trim();
		if (!query) return "Error: 'query' is required.";
		const limit =
			typeof rawArgs.limit === "number" && Number.isFinite(rawArgs.limit) && rawArgs.limit > 0
				? Math.floor(rawArgs.limit)
				: 10;

		let dateRange: ReturnType<typeof parseSearchDateRange>;
		try {
			dateRange = parseSearchDateRange(
				typeof rawArgs.from === "string" ? rawArgs.from : undefined,
				typeof rawArgs.to === "string" ? rawArgs.to : undefined,
			);
		} catch (err) {
			if (err instanceof SearchDateRangeError) return `Error: ${err.message}`;
			throw err;
		}

		const sources = Array.isArray(rawArgs.sources)
			? rawArgs.sources.filter(
					(s): s is "memory" | "message" | "git_commit" | "primer" | "note" =>
						typeof s === "string" && VALID_SOURCES.has(s as never),
				)
			: undefined;

		const diagnostics = createUnifiedSearchDiagnostics();
		const snapshot = getProjectEmbeddingSnapshot(projectIdentity);
		const memoryEnabled = snapshot?.features.memoryEnabled ?? config.memory.enabled;
		const embeddingEnabled = snapshot
			? snapshot.historyEnabled
			: config.embedding.provider !== "off";
		const gitCommitsEnabled =
			snapshot?.gitCommitEnabled ?? config.memory.git_commit_indexing.enabled;

		const idShape = parseIdShapedQuery(query);
		if (idShape && memoryEnabled) {
			const idResults = resolveMemoriesByIdsForSearch({
				db,
				projectPath: projectIdentity,
				ids: idShape,
				limit: Math.max(limit, idShape.length),
				visibleMemoryIds: new Set(),
				diagnostics,
				...dateRange,
			});
			if (idResults !== null) {
				return formatSearchResults(query, idResults, sessionId, diagnostics);
			}
		}

		const results = await unifiedSearch(db, sessionId, projectIdentity, query, {
			limit,
			memoryEnabled,
			embeddingEnabled,
			gitCommitsEnabled,
			sources: sources && sources.length > 0 ? sources : undefined,
			diagnostics,
			...dateRange,
			embedQuery: (text, signal) =>
				withQueryEmbeddingDeadline(
					(embSignal) => embedTextForProject(projectIdentity, text, embSignal, "query"),
					signal,
				),
		});

		return formatSearchResults(query, results, sessionId, diagnostics);
	}

	if (name === "ctx_note") {
		const action = String(rawArgs.action ?? "").trim();
		if (action === "write") {
			const content = String(rawArgs.content ?? "").trim();
			if (!content) return "Error: 'content' is required for write.";
			const surfaceCondition =
				typeof rawArgs.surface_condition === "string" && rawArgs.surface_condition.trim()
					? rawArgs.surface_condition.trim()
					: undefined;
			const anchorOrdinal = getLastIndexedOrdinal(db, sessionId);
			if (surfaceCondition) {
				const compiled = await compileSurfaceCondition(surfaceCondition, {
					projectPath: directory,
				});
				const fields = conditionCompileStorageFields(compiled);
				const note = addNote(db, "smart", {
					content,
					projectPath: projectIdentity,
					sessionId,
					surfaceCondition,
					anchorOrdinal: anchorOrdinal > 0 ? anchorOrdinal : null,
					...fields,
				});
				return `Saved smart note #${note.id} (status=${note.status}).${conditionCompileReplySuffix(compiled)}`;
			}
			const note = addNote(db, "session", {
				content,
				sessionId,
				anchorOrdinal: anchorOrdinal > 0 ? anchorOrdinal : null,
			});
			return `Saved session note #${note.id}.`;
		}

		if (action === "read") {
			const filter = typeof rawArgs.filter === "string" ? rawArgs.filter.trim() : undefined;
			const limit =
				typeof rawArgs.limit === "number" && rawArgs.limit > 0 ? Math.floor(rawArgs.limit) : 25;
			let notes: Note[];
			if (!filter) {
				notes = [
					...getSessionNotes(db, sessionId),
					...getReadySmartNotes(db, projectIdentity),
					...getPendingSmartNotes(db, projectIdentity),
				];
			} else {
				const statusMap: Record<
					string,
					| "active"
					| "pending"
					| "ready"
					| "dismissed"
					| Array<"active" | "pending" | "ready" | "dismissed">
				> = {
					all: ["active", "pending", "ready", "dismissed"],
					active: "active",
					pending: "pending",
					ready: "ready",
					dismissed: "dismissed",
				};
				const status = statusMap[filter] ?? "active";
				notes = [
					...getNotes(db, { sessionId, type: "session", status }),
					...getNotes(db, { projectPath: projectIdentity, type: "smart", status }),
				];
			}
			const noteIds = Array.isArray(rawArgs.note_ids)
				? new Set(rawArgs.note_ids.filter((n): n is number => typeof n === "number"))
				: null;
			if (noteIds && noteIds.size > 0) {
				notes = notes.filter((n) => noteIds.has(n.id));
			}
			return formatNotesList(notes.slice(0, limit));
		}

		if (action === "update") {
			const ids = Array.isArray(rawArgs.note_ids)
				? rawArgs.note_ids.filter((n): n is number => typeof n === "number")
				: [];
			const content = String(rawArgs.content ?? "").trim();
			const noteId = ids.length === 1 ? ids[0] : undefined;
			if (noteId === undefined || !content) {
				return "Error: update requires exactly one id in 'note_ids' and non-empty 'content'.";
			}
			const updated = updateNote(
				db,
				noteId,
				{ content },
				{ sessionId, projectPath: projectIdentity },
			);
			return updated ? `Updated note #${noteId}.` : `Error: Note #${noteId} not found.`;
		}

		if (action === "dismiss") {
			const ids = Array.isArray(rawArgs.note_ids)
				? rawArgs.note_ids.filter((n): n is number => typeof n === "number")
				: [];
			if (ids.length === 0) return "Error: 'note_ids' required for dismiss.";
			const results = dismissNotes(db, ids, { sessionId, projectPath: projectIdentity });
			const dismissed = results.filter((r) => r.outcome === "dismissed").length;
			return `Dismissed ${dismissed} of ${results.length} notes.`;
		}

		return `Error: Unknown ctx_note action "${action}".`;
	}

	if (name === "ctx_status") {
		const activeMemories = getMemoriesByProject(db, projectIdentity).filter(
			(m) => m.status === "active" || m.status === "permanent",
		);
		const byCategory = new Map<string, number>();
		for (const mem of activeMemories) {
			byCategory.set(mem.category, (byCategory.get(mem.category) ?? 0) + 1);
		}
		const categoryBreakdown = [...byCategory.entries()].map(([k, v]) => `${k}=${v}`).join(", ");
		const compartments = getCompartments(db, sessionId);
		const primers = getActivePrimers(db, projectIdentity);
		const sessionNotes = getSessionNotes(db, sessionId);
		const readySmart = getReadySmartNotes(db, projectIdentity);
		const pendingSmart = getPendingSmartNotes(db, projectIdentity);
		const indexedOrdinal = getLastIndexedOrdinal(db, sessionId);
		const historian = resolveHistorianModel(config, "antigravity");
		const dreamer = resolveDreamerTaskModel({
			config,
			harness: "antigravity",
			task: "verify",
		});

		const dbPath = getDatabasePath(db) ?? "unknown";
		const schemaVersion = getPersistedSchemaVersion(db);
		const totalMemoriesRow = db
			.prepare("SELECT count(*) AS cnt FROM memories WHERE status IN ('active', 'permanent')")
			.get() as { cnt: number } | undefined;

		const embeddingModel =
			"model" in config.embedding && typeof config.embedding.model === "string"
				? config.embedding.model
				: "none";
		return [
			"# Magic Context Status (Antigravity)",
			`- Database: \`${dbPath}\` (schema v${schemaVersion} / supported v${LATEST_SUPPORTED_VERSION})`,
			`- Project identity: \`${projectIdentity}\` (${directory})`,
			`- Session ID: \`${sessionId}\``,
			`- Active memories (this project): ${activeMemories.length}${categoryBreakdown ? ` (${categoryBreakdown})` : ""}`,
			`- Active memories (all projects in shared store): ${totalMemoriesRow?.cnt ?? 0}`,
			`- Active primers: ${primers.length}`,
			`- Session compartments: ${compartments.length}`,
			`- Indexed messages (this session): ${indexedOrdinal}`,
			`- Notes: ${sessionNotes.length} session, ${readySmart.length} ready smart, ${pendingSmart.length} pending smart`,
			`- Embeddings: provider=\`${config.embedding.provider}\`, model=\`${embeddingModel}\``,
			`- Historian (antigravity): ${historian.primary ? `\`${historian.primary.model}\`` : "not configured (set historian.antigravity.model)"}`,
			`- Dreamer (antigravity): ${config.dreamer?.disable ? "disabled" : dreamer.primary ? `\`${dreamer.primary.model}\`` : "not configured (set dreamer.antigravity.model)"}`,
			`- Config load status: user=\`${runtime.detailedConfig.sources.userConfig}\`, project=\`${runtime.detailedConfig.sources.projectConfig}\``,
		].join("\n");
	}

	if (name === "ctx_historian") {
		const mode = String(rawArgs.mode ?? "run").trim();
		const transcriptPath = resolveTranscriptPath(
			sessionId,
			contextTranscriptPath ??
				(typeof rawArgs.transcript_path === "string" ? rawArgs.transcript_path : undefined),
		);
		if (!transcriptPath) {
			return `Error: Transcript not found for session "${sessionId}". Pass transcript_path or session_id.`;
		}
		const result = await runAntigravityHistorian({
			db,
			sessionId,
			projectIdentity,
			projectDir: directory,
			transcriptPath,
			config,
			extractionFree: mode === "recomp",
			keepTailMessages:
				typeof rawArgs.keep_tail === "number"
					? Math.max(0, Math.floor(rawArgs.keep_tail))
					: mode === "wrapup"
						? 2
						: undefined,
			force: rawArgs.force === true || mode === "wrapup" || mode === "recomp",
		});
		if (!result.ok) {
			return `Historian failed: ${result.reason ?? "unknown error"}`;
		}
		if (result.skipped) {
			return `Historian skipped: ${result.reason ?? "no eligible range"}`;
		}
		return `Historian complete (messages ${result.range?.start}-${result.range?.end}): added ${result.compartmentsAdded} compartment(s), promoted ${result.factsPromoted} fact(s) to project memory.`;
	}

	if (name === "ctx_dream") {
		const task = typeof rawArgs.task === "string" ? rawArgs.task : "verify";
		const result = await runAntigravityDreamTask({
			db,
			projectIdentity,
			projectDir: directory,
			sessionId,
			config,
			task,
		});
		if (!result.ok) {
			return `Dreamer(${result.task}) failed: ${result.error ?? "unknown error"}`;
		}
		return `Dreamer(${result.task}) completed on ${result.model ?? "configured model"}:\n\n${result.summary}`;
	}

	return `Error: Unknown tool "${name}".`;
}

export async function executeMcpToolResult(
	name: string,
	rawArgs: Record<string, unknown>,
	options: { defaultDir?: string; dbPath?: string } = {},
): Promise<McpToolCallResult> {
	const out = await executeCoreTool(name, rawArgs, options);
	if (typeof out === "string") {
		const isError = out.startsWith("Error:");
		return {
			content: [{ type: "text", text: out }],
			...(isError ? { isError: true } : {}),
		};
	}
	return out;
}

export async function executeMcpTool(
	name: string,
	rawArgs: Record<string, unknown>,
	options: { defaultDir?: string; dbPath?: string } = {},
): Promise<string> {
	const result = await executeMcpToolResult(name, rawArgs, options);
	return result.content.map((block) => block.text).join("\n");
}

let stdoutWriteQueue: Promise<void> = Promise.resolve();

function enqueueStdoutWrite(chunk: string): Promise<void> {
	const writePromise = stdoutWriteQueue.then(
		() =>
			new Promise<void>((resolve, reject) => {
				try {
					process.stdout.write(chunk, (error) => {
						if (error) reject(error);
						else resolve();
					});
				} catch (error) {
					reject(error);
				}
			}),
	);
	stdoutWriteQueue = writePromise.catch(() => {});
	return writePromise;
}

function sendJsonRpc(message: Record<string, unknown>): Promise<void> {
	return enqueueStdoutWrite(`${JSON.stringify(message)}\n`);
}

function endStdoutAndExit(): Promise<void> {
	return new Promise<void>((resolve) => {
		let settled = false;
		const exitNow = () => {
			if (settled) return;
			settled = true;
			resolve();
			process.exit(0);
		};
		const fallback = setTimeout(exitNow, 1_000);
		fallback.unref();
		const finishListener = () => {
			clearTimeout(fallback);
			exitNow();
		};
		const errorListener = () => {
			clearTimeout(fallback);
			exitNow();
		};
		if (process.stdout.writableFinished || process.stdout.destroyed) {
			clearTimeout(fallback);
			exitNow();
			return;
		}
		process.stdout.once("finish", finishListener);
		process.stdout.once("error", errorListener);
		try {
			process.stdout.end(() => {
				clearTimeout(fallback);
				exitNow();
			});
		} catch {
			clearTimeout(fallback);
			exitNow();
		}
	});
}

export async function handleJsonRpcRequest(
	req: JsonRpcRequest,
	options: { defaultDir?: string; dbPath?: string } = {},
): Promise<Record<string, unknown> | null> {
	const { id, method, params } = req;

	if (method === "notifications/initialized" || method === "notifications/cancelled") {
		return null;
	}

	if (method === "ping") {
		return { jsonrpc: "2.0", id, result: {} };
	}

	if (method === "initialize") {
		const protocolVersion =
			typeof params?.protocolVersion === "string" ? params.protocolVersion : "2024-11-05";
		return {
			jsonrpc: "2.0",
			id,
			result: {
				protocolVersion,
				capabilities: {
					tools: {},
					resources: {},
				},
				serverInfo: {
					name: SERVER_NAME,
					version: SERVER_VERSION,
				},
			},
		};
	}

	if (method === "resources/list") {
		return {
			jsonrpc: "2.0",
			id,
			result: {
				resources: [
					{
						uri: SIDEBAR_URI,
						name: "Magic Context Sidebar",
						description:
							"Live context summary, segmented token breakdown, memories, compartments, historian/dreamer status, notes, and quick search.",
						mimeType: SIDEBAR_MIME_TYPE,
						_meta: { ui: { prefersBorder: false } },
					},
				],
			},
		};
	}

	if (method === "resources/read") {
		const uri = typeof params?.uri === "string" ? params.uri : "";
		if (uri !== SIDEBAR_URI) {
			return {
				jsonrpc: "2.0",
				id,
				error: { code: -32602, message: `Unknown resource: ${uri}` },
			};
		}
		try {
			const html = readSidebarHtml();
			return {
				jsonrpc: "2.0",
				id,
				result: {
					contents: [
						{
							uri: SIDEBAR_URI,
							mimeType: SIDEBAR_MIME_TYPE,
							text: html,
							_meta: { ui: { prefersBorder: false } },
						},
					],
				},
			};
		} catch (error) {
			return {
				jsonrpc: "2.0",
				id,
				error: {
					code: -32603,
					message: error instanceof Error ? error.message : String(error),
				},
			};
		}
	}

	if (method === "tools/list") {
		return {
			jsonrpc: "2.0",
			id,
			result: {
				tools: MCP_TOOLS,
			},
		};
	}

	if (method === "tools/call") {
		const toolName = typeof params?.name === "string" ? params.name : "";
		const toolArgs =
			params?.arguments && typeof params.arguments === "object"
				? (params.arguments as Record<string, unknown>)
				: {};
		try {
			const result = await executeMcpToolResult(toolName, toolArgs, options);
			return {
				jsonrpc: "2.0",
				id,
				result: {
					content: result.content,
					...(result.structuredContent !== undefined
						? { structuredContent: result.structuredContent }
						: {}),
					...(result.isError ? { isError: true } : {}),
				},
			};
		} catch (error) {
			const message = error instanceof Error ? error.message : String(error);
			log(`[magic-context][antigravity] mcp tool ${toolName} threw`, error);
			return {
				jsonrpc: "2.0",
				id,
				result: {
					content: [{ type: "text", text: `Error executing ${toolName}: ${message}` }],
					isError: true,
				},
			};
		}
	}

	if (id === undefined) return null;
	return {
		jsonrpc: "2.0",
		id,
		error: {
			code: -32601,
			message: `Method not found: ${method}`,
		},
	};
}

function startStdioServer(): void {
	const rl = readline.createInterface({
		input: process.stdin,
		crlfDelay: Number.POSITIVE_INFINITY,
	});
	let closed = false;
	let pending = 0;
	let finishing = false;

	const finish = () => {
		if (finishing) return;
		finishing = true;
		void (async () => {
			try {
				await stdoutWriteQueue;
			} catch {
				// Ignore queued write failures during shutdown.
			}
			try {
				await shutdownAntigravityRuntime({ closeDb: true });
			} catch {
				// Ignore runtime shutdown failures during exit.
			}
			await endStdoutAndExit();
		})();
	};

	rl.on("line", (line) => {
		const trimmed = line.trim();
		if (!trimmed) return;
		let parsed: JsonRpcRequest;
		try {
			parsed = JSON.parse(trimmed) as JsonRpcRequest;
		} catch {
			void sendJsonRpc({
				jsonrpc: "2.0",
				id: null,
				error: { code: -32700, message: "Parse error" },
			});
			return;
		}

		pending += 1;
		void handleJsonRpcRequest(parsed)
			.then((response) => (response ? sendJsonRpc(response) : undefined))
			.catch((error) => {
				const message = error instanceof Error ? error.message : String(error);
				return sendJsonRpc({
					jsonrpc: "2.0",
					id: parsed.id ?? null,
					error: { code: -32603, message },
				});
			})
			.finally(() => {
				pending -= 1;
				if (closed && pending === 0) finish();
			});
	});

	process.on("SIGINT", finish);
	process.on("SIGTERM", finish);
	rl.on("close", () => {
		closed = true;
		if (pending === 0) finish();
	});
}

if (import.meta.main) {
	startStdioServer();
}
