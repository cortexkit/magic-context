/**
 * Panel snapshot builder for the Magic Context Antigravity sidebar (MCP App).
 *
 * Combines the shared SQLite database (`context.db`) with the active
 * Antigravity `transcript.jsonl` to produce a compact, serializable snapshot
 * for `ctx_panel` / `ctx_panel_data` / `ctx_panel_action`.
 */

import { existsSync, readdirSync, readFileSync, statSync } from "node:fs";
import { homedir } from "node:os";
import { delimiter, join } from "node:path";
import type { LoadResultDetailed, MagicContextPluginConfig } from "@magic-context/core/config";
import { getCompartments } from "@magic-context/core/features/magic-context/compartment-storage";
import { getMemoriesByProject } from "@magic-context/core/features/magic-context/memory";
import { getLastIndexedOrdinal } from "@magic-context/core/features/magic-context/message-index";
import {
	getPendingSmartNotes,
	getReadySmartNotes,
	getSessionNotes,
} from "@magic-context/core/features/magic-context/storage";
import {
	getDatabasePath,
	getPersistedSchemaVersion,
	LATEST_SUPPORTED_VERSION,
} from "@magic-context/core/features/magic-context/storage-db";
import { getActivePrimers } from "@magic-context/core/features/magic-context/storage-primers";
import { estimateTokens } from "@magic-context/core/hooks/magic-context/read-session-formatting";
import {
	resolveDreamerTaskModel,
	resolveHistorianModel,
} from "@magic-context/core/shared/model-resolution";
import type { Database } from "@magic-context/core/shared/sqlite";
import { renderAntigravityM0 } from "./context-renderer";
import { cleanAntigravityUserInput, parseAntigravityTranscript } from "./transcript";

export const PANEL_VERSION = "0.49.169";

export const TOKEN_SEGMENT_COLORS = {
	docs: "#22d3ee",
	profile: "#a3e635",
	compartments: "#60a5fa",
	memories: "#34d399",
	primers: "#c084fc",
	conversation: "#f87171",
	toolCalls: "#fb923c",
} as const;

export type TokenSegmentKey = keyof typeof TOKEN_SEGMENT_COLORS;

export interface TokenBreakdownSegment {
	key: TokenSegmentKey;
	label: string;
	tokens: number;
	color: string;
}

export interface PanelUsage {
	inputTokens: number;
	outputTokens: number;
	cacheReadTokens: number;
	totalInputTokens: number;
	totalCacheReadTokens: number;
	cacheHitRate: number;
	contextLimit: number | null;
	contextLimitEstimated: boolean;
	model: string | null;
	usagePercent: number | null;
}

export interface PanelHistorianRun {
	status: string;
	runKind: string;
	failureReason: string | null;
	createdAt: number;
	compartmentsProduced: number;
	factsEmitted: number;
	rangeStart: number | null;
	rangeEnd: number | null;
}

export interface PanelHistorianInfo {
	configured: boolean;
	model: string | null;
	fallbackCount: number;
	compartmentCount: number;
	coveredRange: { firstStart: number; lastEnd: number } | null;
	lastRun: PanelHistorianRun | null;
}

export interface PanelMemoryInfo {
	projectActiveCount: number;
	sharedActiveCount: number;
	injectedCount: number;
	categories: Array<{ category: string; count: number }>;
	primersCount: number;
}

export interface PanelNoteItem {
	id: number;
	type: "session" | "smart";
	status: "active" | "pending" | "ready";
	title: string;
}

export interface PanelNotesInfo {
	sessionCount: number;
	readySmartCount: number;
	pendingSmartCount: number;
	items: PanelNoteItem[];
}

export interface PanelDreamerRun {
	finishedAt: number;
	startedAt: number;
	tasksSucceeded: number;
	tasksFailed: number;
	tasks: Array<{ name: string; status?: string; error?: string }>;
}

export interface PanelDreamerInfo {
	disabled: boolean;
	model: string | null;
	fallbackCount: number;
	lastRun: PanelDreamerRun | null;
}

export interface PanelIndexingInfo {
	indexedMessages: number;
	totalMessages: number;
	embeddingProvider: string;
	embeddingModel: string;
}

export interface RecentAntigravitySession {
	id: string;
	title: string;
	updatedAt: number;
	messageCount: number;
	projectMatch?: boolean;
}

export interface PanelMeta {
	version: string;
	dbPath: string;
	schemaVersion: number;
	supportedSchemaVersion: number;
	projectIdentity: string;
	projectDir: string;
	sessionId: string;
	transcriptPath: string | null;
	updatedAt: number;
}

export interface PanelSnapshot {
	usage: PanelUsage;
	tokenBreakdown: TokenBreakdownSegment[];
	tokenBreakdownTotal: number;
	historian: PanelHistorianInfo;
	memories: PanelMemoryInfo;
	notes: PanelNotesInfo;
	dreamer: PanelDreamerInfo;
	indexing: PanelIndexingInfo;
	sessions: RecentAntigravitySession[];
	meta: PanelMeta;
}

export interface PanelSearchHit {
	source: string;
	title: string;
	snippet: string;
	score: number;
}

export interface BuildPanelSnapshotOptions {
	db: Database;
	config: MagicContextPluginConfig;
	detailedConfig?: LoadResultDetailed;
	projectDir: string;
	projectIdentity: string;
	sessionId: string;
	transcriptPath?: string | null;
	brainRoots?: string[];
	version?: string;
	now?: number;
}

function countActiveMemoriesInSharedStore(db: Database): number {
	try {
		const row = db
			.prepare("SELECT COUNT(*) AS cnt FROM memories WHERE status IN ('active', 'permanent')")
			.get() as { cnt?: number } | undefined;
		return typeof row?.cnt === "number" ? row.cnt : 0;
	} catch {
		return 0;
	}
}

function getLatestHistorianRun(db: Database, sessionId: string): PanelHistorianRun | null {
	try {
		const row = db
			.prepare(
				`SELECT status, run_kind, failure_reason, created_at, compartments_produced,
				        facts_emitted, chunk_start_ordinal, chunk_end_ordinal
				 FROM historian_runs
				 WHERE session_id = ?
				 ORDER BY id DESC
				 LIMIT 1`,
			)
			.get(sessionId) as
			| {
					status?: string;
					run_kind?: string;
					failure_reason?: string | null;
					created_at?: number;
					compartments_produced?: number;
					facts_emitted?: number;
					chunk_start_ordinal?: number | null;
					chunk_end_ordinal?: number | null;
			  }
			| undefined;
		if (!row) return null;
		return {
			status: typeof row.status === "string" ? row.status : "unknown",
			runKind: typeof row.run_kind === "string" ? row.run_kind : "incremental",
			failureReason: typeof row.failure_reason === "string" ? row.failure_reason : null,
			createdAt: typeof row.created_at === "number" ? row.created_at : 0,
			compartmentsProduced:
				typeof row.compartments_produced === "number" ? row.compartments_produced : 0,
			factsEmitted: typeof row.facts_emitted === "number" ? row.facts_emitted : 0,
			rangeStart: typeof row.chunk_start_ordinal === "number" ? row.chunk_start_ordinal : null,
			rangeEnd: typeof row.chunk_end_ordinal === "number" ? row.chunk_end_ordinal : null,
		};
	} catch {
		return null;
	}
}

function getLatestDreamerRun(
	db: Database,
	projectIdentity: string,
	projectDir: string,
): PanelDreamerRun | null {
	try {
		const selectSql = `SELECT started_at, finished_at, tasks_succeeded, tasks_failed, tasks_json
		                   FROM dream_runs
		                   WHERE project_path = ?
		                   ORDER BY finished_at DESC
		                   LIMIT 1`;
		const row =
			(db.prepare(selectSql).get(projectIdentity) as
				| {
						started_at?: number;
						finished_at?: number;
						tasks_succeeded?: number;
						tasks_failed?: number;
						tasks_json?: string;
				  }
				| undefined) ??
			(db.prepare(selectSql).get(projectDir) as
				| {
						started_at?: number;
						finished_at?: number;
						tasks_succeeded?: number;
						tasks_failed?: number;
						tasks_json?: string;
				  }
				| undefined);
		if (!row) return null;
		let tasks: Array<{ name: string; status?: string; error?: string }> = [];
		if (typeof row.tasks_json === "string" && row.tasks_json.trim()) {
			try {
				const parsed = JSON.parse(row.tasks_json) as unknown;
				if (Array.isArray(parsed)) {
					tasks = parsed
						.filter((item): item is Record<string, unknown> => !!item && typeof item === "object")
						.slice(0, 12)
						.map((task) => ({
							name: typeof task.name === "string" ? task.name : "task",
							...(typeof task.status === "string" ? { status: task.status } : {}),
							...(typeof task.error === "string" ? { error: task.error } : {}),
						}));
				}
			} catch {
				tasks = [];
			}
		}
		return {
			startedAt: typeof row.started_at === "number" ? row.started_at : 0,
			finishedAt: typeof row.finished_at === "number" ? row.finished_at : 0,
			tasksSucceeded: typeof row.tasks_succeeded === "number" ? row.tasks_succeeded : 0,
			tasksFailed: typeof row.tasks_failed === "number" ? row.tasks_failed : 0,
			tasks,
		};
	} catch {
		return null;
	}
}

export function estimateContextLimitFromModel(model?: string | null): {
	limit: number | null;
	estimated: boolean;
} {
	const id = (model ?? "").toLowerCase();
	if (id.includes("claude")) return { limit: 200_000, estimated: true };
	if (id.includes("gemini")) return { limit: 1_000_000, estimated: true };
	if (id.includes("deepseek")) return { limit: 128_000, estimated: true };
	return { limit: null, estimated: true };
}

interface TranscriptUsageScan {
	inputTokens: number;
	cacheReadTokens: number;
	outputTokens: number;
	model: string | null;
	totalInputTokens: number;
	totalCacheReadTokens: number;
	stepsWithUsage: number;
}

export function scanTranscriptUsage(transcriptPath?: string | null): TranscriptUsageScan {
	const result: TranscriptUsageScan = {
		inputTokens: 0,
		cacheReadTokens: 0,
		outputTokens: 0,
		model: null,
		totalInputTokens: 0,
		totalCacheReadTokens: 0,
		stepsWithUsage: 0,
	};
	if (!transcriptPath || !existsSync(transcriptPath)) return result;
	let raw: string;
	try {
		raw = readFileSync(transcriptPath, "utf8");
	} catch {
		return result;
	}
	for (const line of raw.split(/\r?\n/)) {
		if (!line.trim()) continue;
		let step: Record<string, unknown>;
		try {
			step = JSON.parse(line) as Record<string, unknown>;
		} catch {
			continue;
		}
		if (step.type !== "PLANNER_RESPONSE") continue;
		const inTok = typeof step.input_tokens === "number" ? step.input_tokens : null;
		const cacheTok = typeof step.cache_read_tokens === "number" ? step.cache_read_tokens : null;
		const outTok = typeof step.output_tokens === "number" ? step.output_tokens : null;
		if (inTok === null && cacheTok === null && outTok === null) continue;

		// Antigravity reports uncached input_tokens separately from cache_read_tokens;
		// total prompt context used on this step is input + cache_read.
		const stepPromptTokens = (inTok ?? 0) + (cacheTok ?? 0);
		result.stepsWithUsage += 1;
		result.totalInputTokens += stepPromptTokens;
		result.totalCacheReadTokens += cacheTok ?? 0;
		result.inputTokens = stepPromptTokens;
		result.cacheReadTokens = cacheTok ?? 0;
		result.outputTokens = outTok ?? 0;
		result.model = typeof step.model === "string" && step.model.trim() ? step.model : null;
	}
	return result;
}

function extractXmlTagBlock(text: string | null, tag: string): string {
	if (!text) return "";
	const re = new RegExp(`<${tag}(?:\\s[^>]*)?>([\\s\\S]*?)<\\/${tag}>`);
	const match = text.match(re);
	return match?.[0] ?? "";
}

function buildTokenBreakdown(args: {
	m0Text: string | null;
	transcriptPath?: string | null;
}): TokenBreakdownSegment[] {
	const docsBlock = extractXmlTagBlock(args.m0Text, "project-docs");
	const profileBlock = extractXmlTagBlock(args.m0Text, "user-profile");
	const compartmentsBlock = extractXmlTagBlock(args.m0Text, "session-history");
	const memoriesBlock = extractXmlTagBlock(args.m0Text, "project-memory");
	const primersBlock = extractXmlTagBlock(args.m0Text, "primers");

	const conversationParts: string[] = [];
	const toolParts: string[] = [];
	if (args.transcriptPath && existsSync(args.transcriptPath)) {
		const parsed = parseAntigravityTranscript(args.transcriptPath);
		for (const message of parsed.messages) {
			for (const part of message.parts) {
				if (!part || typeof part !== "object") continue;
				const rec = part as Record<string, unknown>;
				if (rec.type === "text" && typeof rec.text === "string" && rec.text.trim()) {
					conversationParts.push(rec.text);
				} else if (rec.type === "tool") {
					const toolName = typeof rec.tool === "string" ? rec.tool : "";
					const state = rec.state as Record<string, unknown> | undefined;
					const input = state?.input !== undefined ? JSON.stringify(state.input) : "";
					const output = state?.output !== undefined ? String(state.output) : "";
					toolParts.push(`${toolName}\n${input}\n${output}`);
				}
			}
		}
	}

	return [
		{
			key: "docs",
			label: "Docs",
			tokens: docsBlock ? estimateTokens(docsBlock) : 0,
			color: TOKEN_SEGMENT_COLORS.docs,
		},
		{
			key: "profile",
			label: "User Profile",
			tokens: profileBlock ? estimateTokens(profileBlock) : 0,
			color: TOKEN_SEGMENT_COLORS.profile,
		},
		{
			key: "compartments",
			label: "Compartments",
			tokens: compartmentsBlock ? estimateTokens(compartmentsBlock) : 0,
			color: TOKEN_SEGMENT_COLORS.compartments,
		},
		{
			key: "memories",
			label: "Memories",
			tokens: memoriesBlock ? estimateTokens(memoriesBlock) : 0,
			color: TOKEN_SEGMENT_COLORS.memories,
		},
		{
			key: "primers",
			label: "Primers",
			tokens: primersBlock ? estimateTokens(primersBlock) : 0,
			color: TOKEN_SEGMENT_COLORS.primers,
		},
		{
			key: "conversation",
			label: "Conversation",
			tokens: conversationParts.length > 0 ? estimateTokens(conversationParts.join("\n")) : 0,
			color: TOKEN_SEGMENT_COLORS.conversation,
		},
		{
			key: "toolCalls",
			label: "Tool Calls",
			tokens: toolParts.length > 0 ? estimateTokens(toolParts.join("\n")) : 0,
			color: TOKEN_SEGMENT_COLORS.toolCalls,
		},
	];
}

function defaultBrainRoots(): string[] {
	const envRoots = process.env.MC_AGY_BRAIN_ROOTS?.trim();
	if (envRoots) {
		return envRoots
			.split(delimiter)
			.map((entry) => entry.trim())
			.filter(Boolean);
	}
	const home = process.env.HOME ?? process.env.USERPROFILE ?? homedir();
	if (!home) return [];
	return [
		join(home, ".gemini", "antigravity", "brain"),
		join(home, ".gemini", "antigravity-cli", "brain"),
		join(home, ".gemini", "antigravity-ide", "brain"),
	];
}

function scanSessionTranscript(txPath: string): {
	title: string;
	messageCount: number;
	rawContents: string[];
} {
	let raw = "";
	try {
		raw = readFileSync(txPath, "utf8");
	} catch {
		return { title: "Untitled session", messageCount: 0, rawContents: [] };
	}
	let title = "";
	let messageCount = 0;
	const rawContents: string[] = [];
	for (const line of raw.split(/\r?\n/)) {
		if (!line.trim()) continue;
		let step: Record<string, unknown>;
		try {
			step = JSON.parse(line) as Record<string, unknown>;
		} catch {
			continue;
		}
		if (step.type === "USER_INPUT") {
			if (typeof step.content === "string") {
				rawContents.push(step.content);
				const cleaned = cleanAntigravityUserInput(step.content);
				if (
					cleaned &&
					!cleaned.includes("<magic-context>") &&
					!cleaned.includes("<project-memory>") &&
					!cleaned.includes("<ctx-search-hint>") &&
					!cleaned.includes("<session-history>")
				) {
					messageCount += 1;
					if (!title) {
						const firstLine = cleaned.split(/\r?\n/)[0]?.trim() || cleaned;
						title = firstLine.length > 80 ? `${firstLine.slice(0, 79)}…` : firstLine;
					}
				}
			}
			continue;
		}
		if (step.type === "PLANNER_RESPONSE") {
			const response =
				typeof step.response === "string"
					? step.response
					: typeof step.content === "string"
						? step.content
						: "";
			if (typeof step.response === "string") rawContents.push(step.response);
			const hasToolCalls = Array.isArray(step.tool_calls) && step.tool_calls.length > 0;
			if (response.trim() || hasToolCalls) {
				messageCount += 1;
			}
		}
	}
	return {
		title: title || "Untitled session",
		messageCount,
		rawContents,
	};
}

export function listRecentAntigravitySessions(options: {
	projectDir?: string;
	projectIdentity?: string;
	currentSessionId?: string;
	brainRoots?: string[];
	limit?: number;
}): RecentAntigravitySession[] {
	const roots = options.brainRoots ?? defaultBrainRoots();
	const limit = Math.max(1, Math.min(50, options.limit ?? 15));
	const byId = new Map<string, RecentAntigravitySession>();
	const projectDir = options.projectDir?.trim() ?? "";
	const projectIdentity = options.projectIdentity?.trim() ?? "";

	for (const root of roots) {
		if (!root || !existsSync(root)) continue;
		let entries: Array<{ name: string; isDirectory: () => boolean }>;
		try {
			entries = readdirSync(root, { withFileTypes: true });
		} catch {
			continue;
		}
		for (const entry of entries) {
			if (!entry.isDirectory()) continue;
			const id = entry.name;
			const base = join(root, id, ".system_generated", "logs");
			const txPath = join(base, "transcript.jsonl");
			const fullPath = join(base, "transcript_full.jsonl");
			const activePath = existsSync(txPath) ? txPath : existsSync(fullPath) ? fullPath : null;
			if (!activePath) continue;
			let updatedAt = 0;
			try {
				updatedAt = statSync(activePath).mtimeMs;
				if (existsSync(fullPath) && fullPath !== activePath) {
					updatedAt = Math.max(updatedAt, statSync(fullPath).mtimeMs);
				}
			} catch {
				continue;
			}
			const scanned = scanSessionTranscript(activePath);
			const matchesProject =
				id === options.currentSessionId ||
				(projectDir.length > 0 &&
					scanned.rawContents.some(
						(content) => content.includes(projectDir) || content.includes(projectIdentity),
					));
			const existing = byId.get(id);
			if (existing && existing.updatedAt >= updatedAt) continue;
			byId.set(id, {
				id,
				title: scanned.title,
				updatedAt,
				messageCount: scanned.messageCount,
				...(matchesProject ? { projectMatch: true } : {}),
			});
		}
	}

	return [...byId.values()].sort((a, b) => b.updatedAt - a.updatedAt).slice(0, limit);
}

function resolveEmbeddingInfo(config: MagicContextPluginConfig): {
	provider: string;
	model: string;
} {
	const provider =
		typeof config.embedding?.provider === "string" ? config.embedding.provider : "off";
	const configuredModel =
		"model" in config.embedding &&
		typeof config.embedding.model === "string" &&
		config.embedding.model.trim()
			? config.embedding.model.trim()
			: "";
	if (provider === "local") {
		return { provider, model: configuredModel || "Xenova/all-MiniLM-L6-v2" };
	}
	if (configuredModel) return { provider, model: configuredModel };
	return { provider, model: provider === "off" ? "none" : "default" };
}

export function buildPanelSnapshot(options: BuildPanelSnapshotOptions): PanelSnapshot {
	const { db, config, projectDir, projectIdentity, sessionId, transcriptPath = null } = options;
	const now = options.now ?? Date.now();
	const version = options.version ?? PANEL_VERSION;

	const m0 = renderAntigravityM0({
		db,
		projectIdentity,
		projectDir,
		sessionId,
		config,
	});
	const tokenBreakdown = buildTokenBreakdown({ m0Text: m0.text, transcriptPath });
	const tokenBreakdownTotal = tokenBreakdown.reduce((sum, seg) => sum + seg.tokens, 0);

	const usageScan = scanTranscriptUsage(transcriptPath);
	const limitInfo = estimateContextLimitFromModel(usageScan.model);
	const cacheHitRate =
		usageScan.totalInputTokens > 0
			? Math.max(0, Math.min(1, usageScan.totalCacheReadTokens / usageScan.totalInputTokens))
			: 0;
	const usagePercent =
		limitInfo.limit && limitInfo.limit > 0
			? Math.round((usageScan.inputTokens / limitInfo.limit) * 100 * 1000) / 1000
			: null;

	const compartments = getCompartments(db, sessionId);
	const historianModel = resolveHistorianModel(config, "antigravity");
	const coveredRange =
		compartments.length > 0
			? {
					firstStart: compartments[0]?.startMessage ?? 0,
					lastEnd: compartments[compartments.length - 1]?.endMessage ?? 0,
				}
			: null;
	const lastHistorianRun = getLatestHistorianRun(db, sessionId);

	const projectActiveMemories = getMemoriesByProject(db, projectIdentity).filter(
		(m) => m.status === "active" || m.status === "permanent",
	);
	const categoryCounts = new Map<string, number>();
	for (const memory of projectActiveMemories) {
		categoryCounts.set(memory.category, (categoryCounts.get(memory.category) ?? 0) + 1);
	}
	const categories = [...categoryCounts.entries()]
		.map(([category, count]) => ({ category, count }))
		.sort((a, b) => b.count - a.count || a.category.localeCompare(b.category));
	const primers = getActivePrimers(db, projectIdentity);

	const sessionNotes = getSessionNotes(db, sessionId);
	const readySmartNotes = getReadySmartNotes(db, projectIdentity);
	const pendingSmartNotes = getPendingSmartNotes(db, projectIdentity);
	const noteItems: PanelNoteItem[] = [...readySmartNotes, ...sessionNotes]
		.slice(0, 10)
		.map((note) => {
			const firstLine = note.content.split(/\r?\n/)[0]?.trim() ?? note.content.trim();
			return {
				id: note.id,
				type: note.type,
				status: note.status as PanelNoteItem["status"],
				title: firstLine.length > 100 ? `${firstLine.slice(0, 99)}…` : firstLine,
			};
		});

	const dreamerDisabled = config.dreamer?.disable === true;
	const resolvedDreamer = resolveDreamerTaskModel({
		config,
		harness: "antigravity",
		task: "verify",
	});
	const lastDreamerRun = getLatestDreamerRun(db, projectIdentity, projectDir);

	const embeddingInfo = resolveEmbeddingInfo(config);
	const indexedMessages = getLastIndexedOrdinal(db, sessionId);
	const totalMessages =
		transcriptPath && existsSync(transcriptPath)
			? parseAntigravityTranscript(transcriptPath).messages.length
			: 0;

	const sessions = listRecentAntigravitySessions({
		projectDir,
		projectIdentity,
		currentSessionId: sessionId,
		brainRoots: options.brainRoots,
		limit: 15,
	});

	let dbPath = "unknown";
	let schemaVersion = 0;
	try {
		dbPath = getDatabasePath(db) ?? "unknown";
		schemaVersion = getPersistedSchemaVersion(db);
	} catch {
		// Keep snapshot resilient if schema meta is unavailable.
	}

	return {
		usage: {
			inputTokens: usageScan.inputTokens,
			outputTokens: usageScan.outputTokens,
			cacheReadTokens: usageScan.cacheReadTokens,
			totalInputTokens: usageScan.totalInputTokens,
			totalCacheReadTokens: usageScan.totalCacheReadTokens,
			cacheHitRate,
			contextLimit: limitInfo.limit,
			contextLimitEstimated: limitInfo.estimated,
			model: usageScan.model,
			usagePercent,
		},
		tokenBreakdown,
		tokenBreakdownTotal,
		historian: {
			configured: Boolean(historianModel.primary),
			model: historianModel.primary?.model ?? null,
			fallbackCount: historianModel.fallbacks.length,
			compartmentCount: compartments.length,
			coveredRange,
			lastRun: lastHistorianRun,
		},
		memories: {
			projectActiveCount: projectActiveMemories.length,
			sharedActiveCount: countActiveMemoriesInSharedStore(db),
			injectedCount: m0.injectedMemoryIds.length,
			categories,
			primersCount: primers.length,
		},
		notes: {
			sessionCount: sessionNotes.length,
			readySmartCount: readySmartNotes.length,
			pendingSmartCount: pendingSmartNotes.length,
			items: noteItems,
		},
		dreamer: {
			disabled: dreamerDisabled,
			model: resolvedDreamer.primary?.model ?? null,
			fallbackCount: resolvedDreamer.fallbacks.length,
			lastRun: lastDreamerRun,
		},
		indexing: {
			indexedMessages,
			totalMessages,
			embeddingProvider: embeddingInfo.provider,
			embeddingModel: embeddingInfo.model,
		},
		sessions,
		meta: {
			version,
			dbPath,
			schemaVersion,
			supportedSchemaVersion: LATEST_SUPPORTED_VERSION,
			projectIdentity,
			projectDir,
			sessionId,
			transcriptPath,
			updatedAt: now,
		},
	};
}

export function formatPanelSnapshotSummary(snapshot: PanelSnapshot): string {
	const { usage, historian, memories, notes, dreamer, indexing, meta } = snapshot;
	const usageLine =
		usage.contextLimit && usage.contextLimit > 0
			? `${usage.inputTokens.toLocaleString()} / ${usage.contextLimit.toLocaleString()} tokens (${usage.usagePercent ?? 0}% · ${Math.round(usage.cacheHitRate * 100)}% cached)`
			: `${usage.inputTokens.toLocaleString()} input tokens (${Math.round(usage.cacheHitRate * 100)}% cached)`;
	return [
		`# Magic Context Panel — ${meta.projectIdentity}`,
		`- Session: \`${meta.sessionId}\` (${meta.projectDir})`,
		`- Context usage: ${usageLine}${usage.model ? ` · model=\`${usage.model}\`` : ""}`,
		`- Historian: ${historian.compartmentCount} compartment(s)${historian.coveredRange ? ` (${historian.coveredRange.firstStart}–${historian.coveredRange.lastEnd})` : ""} · model=${historian.model ? `\`${historian.model}\`` : "unconfigured"}${historian.lastRun ? ` · last=${historian.lastRun.status}` : ""}`,
		`- Memories: ${memories.injectedCount}/${memories.projectActiveCount} injected (${memories.sharedActiveCount} shared across OC/Pi/AGY) · ${memories.primersCount} primer(s)`,
		`- Notes: ${notes.sessionCount} session, ${notes.readySmartCount} ready smart, ${notes.pendingSmartCount} pending smart`,
		`- Dreamer: ${dreamer.disabled ? "disabled" : dreamer.model ? `\`${dreamer.model}\`` : "unconfigured"}${dreamer.lastRun ? ` · last ${dreamer.lastRun.tasksSucceeded} ok / ${dreamer.lastRun.tasksFailed} failed` : ""}`,
		`- Indexing: ${indexing.indexedMessages}/${indexing.totalMessages} messages indexed · embeddings=${indexing.embeddingProvider}:${indexing.embeddingModel}`,
		`- Schema: v${meta.schemaVersion} / supported v${meta.supportedSchemaVersion}`,
	].join("\n");
}
