/**
 * Cache-stable m[0] baseline and m[1] delta + auto-search renderer for Antigravity.
 *
 * Antigravity's trajectory is append-only: injecting m[0] once on SessionStart
 * (or the first PreInvocation) places `<project-docs>`, `<user-profile>`,
 * `<project-memory>`, `<primers>`, and `<session-history>` at the top of the
 * conversation so the provider prompt cache stays stable for the whole session.
 *
 * Subsequent turns only append a compact delta (`m[1]`) when new memories,
 * memory mutations, compartments, ready smart notes, or high-signal vague-recall
 * auto-search hints appear.
 */

import type { MagicContextPluginConfig } from "@magic-context/core/config";
import {
	escapeXmlAttr,
	escapeXmlContent,
	getCompartments,
} from "@magic-context/core/features/magic-context/compartment-storage";
import { V2_MEMORY_CATEGORIES } from "@magic-context/core/features/magic-context/memory/constants";
import {
	embedTextForProject,
	getProjectEmbeddingSnapshot,
} from "@magic-context/core/features/magic-context/memory/embedding";
import { compareMemorySelectionPriority } from "@magic-context/core/features/magic-context/memory/memory-selection";
import { createMemoryVisibilityPolicy } from "@magic-context/core/features/magic-context/memory/memory-visibility";
import {
	getMaxMemoryIdForProjects,
	getMemoriesByProjects,
} from "@magic-context/core/features/magic-context/memory/storage-memory";
import type { Memory } from "@magic-context/core/features/magic-context/memory/types";
import {
	type UnifiedSearchResult,
	unifiedSearch,
} from "@magic-context/core/features/magic-context/search";
import {
	getMaxMemoryMutationIdForProjects,
	getMemoryMutationsForRenderByProjects,
	getReadySmartNotes,
	getSessionNotes,
	readProjectDocsCanonical,
} from "@magic-context/core/features/magic-context/storage";
import { getActivePrimers } from "@magic-context/core/features/magic-context/storage-primers";
import { getActiveUserMemories } from "@magic-context/core/features/magic-context/user-memory/storage-user-memory";
import {
	expandWorkspaceIdentitySetWithAliases,
	resolveWorkspaceIdentitySet,
	sourceNameForMemory,
} from "@magic-context/core/features/magic-context/workspaces";
import {
	buildAutoSearchHint,
	selectAutoSearchResults,
} from "@magic-context/core/hooks/magic-context/auto-search-hint";
import { renderDecayedCompartments } from "@magic-context/core/hooks/magic-context/decay-render";
import { estimateTokens } from "@magic-context/core/hooks/magic-context/read-session-formatting";
import { renderUserProfileContent } from "@magic-context/core/hooks/magic-context/user-profile-render";
import type { Database } from "@magic-context/core/shared/sqlite";
import type { AntigravityHookState } from "./hook-state";

const DEFAULT_MEMORY_BUDGET_TOKENS = 6_000;
const DEFAULT_HISTORY_BUDGET_TOKENS = 8_000;
const DEFAULT_PRIMER_BUDGET_TOKENS = 2_000;
const AUTO_SEARCH_TIMEOUT_MS = 350;
const MIN_AUTO_SEARCH_QUERY_CHARS = 12;

export interface M0RenderResult {
	text: string | null;
	maxMemoryId: number;
	maxMemoryMutationId: number;
	injectedMemoryIds: number[];
	lastCompartmentSeq: number;
	surfacedNoteIds: number[];
}

export interface M1DeltaRenderResult {
	text: string | null;
	nextState: AntigravityHookState;
}

function getWorkspaceProjects(
	db: Database,
	projectIdentity: string,
): {
	allProjectIds: string[];
	workspaceInfo: ReturnType<typeof resolveWorkspaceIdentitySet>;
	canonicalByStoredPath: Map<string, string>;
} {
	const workspaceInfo = resolveWorkspaceIdentitySet(db, projectIdentity);
	const expanded = expandWorkspaceIdentitySetWithAliases(db, workspaceInfo.identities);
	return {
		allProjectIds: expanded.expandedIdentities,
		workspaceInfo,
		canonicalByStoredPath: expanded.canonicalIdentityByStoredPath,
	};
}

function selectVisibleMemories(
	db: Database,
	projectIdentity: string,
	allProjectIds: string[],
	minIdExclusive = 0,
): Memory[] {
	const policy = createMemoryVisibilityPolicy(db, projectIdentity);
	const raw = getMemoriesByProjects(db, allProjectIds).filter((memory) => {
		if (memory.status !== "active" && memory.status !== "permanent") return false;
		if (memory.id <= minIdExclusive) return false;
		return policy.visible(memory);
	});
	return raw.sort(compareMemorySelectionPriority);
}

function renderMemoryLines(
	memories: Memory[],
	projectIdentity: string,
	workspaceInfo: ReturnType<typeof resolveWorkspaceIdentitySet>,
	canonicalByStoredPath: ReadonlyMap<string, string>,
	budgetTokens: number,
): { block: string; includedIds: number[] } {
	if (memories.length === 0) return { block: "", includedIds: [] };

	const byCategory = new Map<string, Memory[]>();
	for (const cat of V2_MEMORY_CATEGORIES) {
		byCategory.set(cat, []);
	}
	for (const memory of memories) {
		const bucket = byCategory.get(memory.category) ?? [];
		bucket.push(memory);
		byCategory.set(memory.category, bucket);
	}

	const lines: string[] = [];
	const includedIds: number[] = [];
	let usedTokens = 0;

	for (const [category, items] of byCategory.entries()) {
		if (items.length === 0) continue;
		const categoryLines: string[] = [];
		for (const memory of items) {
			const sourceName =
				memory.projectPath !== projectIdentity
					? sourceNameForMemory(
							memory.projectPath,
							projectIdentity,
							workspaceInfo.identities,
							workspaceInfo.namesByIdentity,
							canonicalByStoredPath,
						)
					: undefined;
			const sourceTag = sourceName ? ` [from: ${sourceName}]` : "";
			const line = `- #${memory.id}${sourceTag}: ${memory.content.replace(/\s+/g, " ").trim()}`;
			const lineTokens = estimateTokens(line);
			if (budgetTokens > 0 && usedTokens + lineTokens > budgetTokens && includedIds.length > 0) {
				break;
			}
			categoryLines.push(line);
			includedIds.push(memory.id);
			usedTokens += lineTokens;
		}
		if (categoryLines.length > 0) {
			lines.push(`### ${category}`, ...categoryLines);
		}
	}

	if (includedIds.length === 0) return { block: "", includedIds: [] };
	const omitted = memories.length - includedIds.length;
	const footer = omitted > 0 ? `\n(${omitted} additional memories available via ctx_search)` : "";
	return {
		block: `<project-memory>\n${lines.join("\n")}${footer}\n</project-memory>`,
		includedIds,
	};
}

function renderProjectDocsBlock(projectDir: string, injectDocs: boolean): string {
	if (!injectDocs) return "";
	try {
		const docs = readProjectDocsCanonical(projectDir);
		if (!docs?.renderedBlock?.trim()) return "";
		return docs.renderedBlock.trim();
	} catch {
		return "";
	}
}

function renderUserProfileBlock(db: Database): string {
	try {
		const userMemories = getActiveUserMemories(db);
		if (userMemories.length === 0) return "";
		const lines = userMemories.map((item) => `- ${renderUserProfileContent(item.content.trim())}`);
		return `<user-profile>\n${lines.join("\n")}\n</user-profile>`;
	} catch {
		return "";
	}
}

function renderPrimersBlock(db: Database, projectIdentity: string): string {
	try {
		const primers = getActivePrimers(db, projectIdentity);
		if (primers.length === 0) return "";
		const blocks: string[] = [];
		let tokens = 0;
		for (const primer of primers) {
			const entry = `<primer id="${primer.id}" question="${escapeXmlAttr(primer.question)}">\n${escapeXmlContent(primer.answer.trim())}\n</primer>`;
			const entryTokens = estimateTokens(entry);
			if (tokens + entryTokens > DEFAULT_PRIMER_BUDGET_TOKENS && blocks.length > 0) break;
			blocks.push(entry);
			tokens += entryTokens;
		}
		if (blocks.length === 0) return "";
		return `<primers>\n${blocks.join("\n")}\n</primers>`;
	} catch {
		return "";
	}
}

function renderNotesBlock(
	db: Database,
	sessionId: string,
	projectIdentity: string,
	excludeNoteIds: ReadonlySet<number> = new Set(),
): { block: string; noteIds: number[] } {
	try {
		const sessionNotes = getSessionNotes(db, sessionId);
		const readySmartNotes = getReadySmartNotes(db, projectIdentity);
		const combined = [...readySmartNotes, ...sessionNotes].filter(
			(note) => !excludeNoteIds.has(note.id),
		);
		if (combined.length === 0) return { block: "", noteIds: [] };
		const lines = combined.map((note) => {
			const tag = note.type === "smart" ? "[SMART NOTE READY]" : "[NOTE]";
			const firstLine = note.content.split(/\r?\n/)[0]?.trim() ?? note.content.trim();
			return `- #${note.id} ${tag} ${firstLine}`;
		});
		return {
			block: `<active-notes>\n${lines.join("\n")}\nUse ctx_note(action="read", note_ids=[...]) for full text or action="dismiss" when resolved.\n</active-notes>`,
			noteIds: combined.map((n) => n.id),
		};
	} catch {
		return { block: "", noteIds: [] };
	}
}

/**
 * Render the cache-stable baseline (`m[0]`) injected once at SessionStart.
 */
export function renderAntigravityM0(args: {
	db: Database;
	projectIdentity: string;
	projectDir: string;
	sessionId: string;
	config: MagicContextPluginConfig;
}): M0RenderResult {
	const { db, projectIdentity, projectDir, sessionId, config } = args;
	const sections: string[] = [];

	const docsBlock = renderProjectDocsBlock(projectDir, config.dreamer?.inject_docs !== false);
	if (docsBlock) sections.push(docsBlock);

	const userProfileBlock = renderUserProfileBlock(db);
	if (userProfileBlock) sections.push(userProfileBlock);

	const { allProjectIds, workspaceInfo, canonicalByStoredPath } = getWorkspaceProjects(
		db,
		projectIdentity,
	);

	let maxMemoryId = 0;
	let maxMemoryMutationId = 0;
	let injectedMemoryIds: number[] = [];

	if (config.memory.enabled) {
		maxMemoryId = getMaxMemoryIdForProjects(db, allProjectIds);
		maxMemoryMutationId = getMaxMemoryMutationIdForProjects(db, allProjectIds) ?? 0;
		const visibleMemories = selectVisibleMemories(db, projectIdentity, allProjectIds);
		const budgetTokens = config.memory.injection_budget_tokens ?? DEFAULT_MEMORY_BUDGET_TOKENS;
		const rendered = renderMemoryLines(
			visibleMemories,
			projectIdentity,
			workspaceInfo,
			canonicalByStoredPath,
			budgetTokens,
		);
		if (rendered.block) {
			sections.push(rendered.block);
			injectedMemoryIds = rendered.includedIds;
		}
	}

	const primersBlock = renderPrimersBlock(db, projectIdentity);
	if (primersBlock) sections.push(primersBlock);

	const compartments = getCompartments(db, sessionId);
	let lastCompartmentSeq = 0;
	if (compartments.length > 0) {
		lastCompartmentSeq = compartments[compartments.length - 1]?.sequence ?? 0;
		const renderedHistory = renderDecayedCompartments({
			compartments,
			historyBudgetTokens: DEFAULT_HISTORY_BUDGET_TOKENS,
		});
		if (renderedHistory) {
			sections.push(`<session-history>\n${renderedHistory}\n</session-history>`);
		}
	}

	const notes = renderNotesBlock(db, sessionId, projectIdentity);
	if (notes.block) sections.push(notes.block);

	if (sections.length === 0) {
		return {
			text: null,
			maxMemoryId,
			maxMemoryMutationId,
			injectedMemoryIds,
			lastCompartmentSeq,
			surfacedNoteIds: notes.noteIds,
		};
	}

	const text = [
		'<magic-context harness="antigravity" slot="m0">',
		...sections,
		"</magic-context>",
	].join("\n\n");

	return {
		text,
		maxMemoryId,
		maxMemoryMutationId,
		injectedMemoryIds,
		lastCompartmentSeq,
		surfacedNoteIds: notes.noteIds,
	};
}

function normalizeAutoSearchCompareText(text: string): string {
	return text
		.toLowerCase()
		.replace(/[^\p{L}\p{N}\s]+/gu, " ")
		.replace(/\s+/g, " ")
		.trim();
}

/**
 * Suppress `<ctx-search-hint>` self-echoes for `message` hits that belong to the
 * current conversation or whose normalized content just repeats the user's turn.
 */
export function isAutoSearchMessageSelfEcho(
	result: UnifiedSearchResult,
	currentSessionId: string,
	query: string,
): boolean {
	if (result.source !== "message") return false;
	const resultSessionId = (result as { sessionId?: unknown }).sessionId;
	if (typeof resultSessionId === "string" && resultSessionId === currentSessionId) {
		return true;
	}
	const normalizedQuery = normalizeAutoSearchCompareText(query);
	if (!normalizedQuery) return false;
	const normalizedContent = normalizeAutoSearchCompareText(result.content);
	if (!normalizedContent) return false;
	if (normalizedContent === normalizedQuery) return true;
	if (normalizedContent.includes(normalizedQuery)) return true;
	if (
		normalizedQuery.includes(normalizedContent) &&
		normalizedContent.length >= MIN_AUTO_SEARCH_QUERY_CHARS
	) {
		return true;
	}
	return false;
}

async function runBoundedAutoSearchHint(args: {
	db: Database;
	projectIdentity: string;
	sessionId: string;
	query: string;
	visibleMemoryIds: ReadonlySet<number>;
	config: MagicContextPluginConfig;
}): Promise<string | null> {
	const { db, projectIdentity, sessionId, query, visibleMemoryIds, config } = args;
	const autoSearch = config.memory.auto_search;
	if (autoSearch && autoSearch.enabled === false) return null;
	const trimmed = query.trim();
	if (trimmed.length < MIN_AUTO_SEARCH_QUERY_CHARS) return null;

	const snapshot = getProjectEmbeddingSnapshot(projectIdentity);
	const embeddingEnabled = Boolean(snapshot?.historyEnabled);
	const threshold = autoSearch?.score_threshold ?? 0.35;
	const maxResults = 3;

	const controller = new AbortController();
	const timer = setTimeout(() => controller.abort(), AUTO_SEARCH_TIMEOUT_MS);
	try {
		const results = await unifiedSearch(db, sessionId, projectIdentity, trimmed, {
			limit: Math.max(maxResults * 2, 6),
			memoryEnabled: config.memory.enabled,
			embeddingEnabled,
			gitCommitsEnabled: config.memory.git_commit_indexing.enabled,
			visibleMemoryIds: new Set(visibleMemoryIds),
			embedQuery: embeddingEnabled
				? (text, signal) => embedTextForProject(projectIdentity, text, signal, "query")
				: undefined,
			signal: controller.signal,
		});
		const filtered = results.filter(
			(result) => !isAutoSearchMessageSelfEcho(result, sessionId, trimmed),
		);
		const selected = selectAutoSearchResults(filtered, threshold);
		if (selected.length === 0) return null;
		return buildAutoSearchHint(selected, {
			query: trimmed,
			maxFragments: maxResults,
		});
	} catch {
		return null;
	} finally {
		clearTimeout(timer);
	}
}

/**
 * Render an incremental `m[1]` delta + vague-recall auto-search hint for a new
 * user turn (`PreInvocation` when `invocationNum === 0`). Returns `text: null`
 * when nothing changed so no extra step is injected.
 */
export async function renderAntigravityM1Delta(args: {
	db: Database;
	projectIdentity: string;
	sessionId: string;
	state: AntigravityHookState;
	lastUserInput?: string;
	config: MagicContextPluginConfig;
}): Promise<M1DeltaRenderResult> {
	const { db, projectIdentity, sessionId, state, lastUserInput, config } = args;
	const sections: string[] = [];

	let maxMemoryId = state.maxMemoryId;
	let maxMemoryMutationId = state.maxMemoryMutationId;
	const injectedMemorySet = new Set(state.injectedMemoryIds);
	let lastCompartmentSeq = state.lastCompartmentSeq;
	const surfacedNoteSet = new Set(state.surfacedNoteIds);

	if (config.memory.enabled) {
		const { allProjectIds, workspaceInfo, canonicalByStoredPath } = getWorkspaceProjects(
			db,
			projectIdentity,
		);
		const currentMaxId = getMaxMemoryIdForProjects(db, allProjectIds);
		if (currentMaxId > maxMemoryId) {
			const newMemories = selectVisibleMemories(db, projectIdentity, allProjectIds, maxMemoryId);
			if (newMemories.length > 0) {
				const rendered = renderMemoryLines(
					newMemories,
					projectIdentity,
					workspaceInfo,
					canonicalByStoredPath,
					2_000,
				);
				if (rendered.block) {
					sections.push(
						rendered.block
							.replace("<project-memory>", "<project-memory-delta>")
							.replace("</project-memory>", "</project-memory-delta>"),
					);
					for (const id of rendered.includedIds) injectedMemorySet.add(id);
				}
			}
			maxMemoryId = currentMaxId;
		}

		const currentMaxMutationId = getMaxMemoryMutationIdForProjects(db, allProjectIds) ?? 0;
		if (currentMaxMutationId > maxMemoryMutationId) {
			const mutations = getMemoryMutationsForRenderByProjects(
				db,
				allProjectIds,
				maxMemoryMutationId,
				[...injectedMemorySet],
			);
			if (mutations.length > 0) {
				const lines = mutations.map((m) =>
					m.mutationType === "archive" ||
					m.mutationType === "delete" ||
					m.mutationType === "superseded"
						? `- Archived memory #${m.targetMemoryId}${m.supersededById ? ` (superseded by #${m.supersededById})` : ""}`
						: `- Updated memory #${m.targetMemoryId}: ${m.newContent?.replace(/\s+/g, " ").trim() ?? ""}`,
				);
				sections.push(`<memory-updates>\n${lines.join("\n")}\n</memory-updates>`);
			}
			maxMemoryMutationId = currentMaxMutationId;
		}
	}

	const newCompartments = getCompartments(db, sessionId).filter(
		(c) => c.sequence > lastCompartmentSeq,
	);
	if (newCompartments.length > 0) {
		lastCompartmentSeq =
			newCompartments[newCompartments.length - 1]?.sequence ?? lastCompartmentSeq;
		const rendered = renderDecayedCompartments({
			compartments: newCompartments,
			historyBudgetTokens: 2_500,
		});
		if (rendered) {
			sections.push(`<session-history-delta>\n${rendered}\n</session-history-delta>`);
		}
	}

	const notes = renderNotesBlock(db, sessionId, projectIdentity, surfacedNoteSet);
	if (notes.block) {
		sections.push(notes.block);
		for (const id of notes.noteIds) surfacedNoteSet.add(id);
	}

	if (lastUserInput?.trim()) {
		const hint = await runBoundedAutoSearchHint({
			db,
			projectIdentity,
			sessionId,
			query: lastUserInput,
			visibleMemoryIds: injectedMemorySet,
			config,
		});
		if (hint) sections.push(hint);
	}

	const nextState: AntigravityHookState = {
		...state,
		maxMemoryId,
		maxMemoryMutationId,
		injectedMemoryIds: [...injectedMemorySet],
		lastCompartmentSeq,
		surfacedNoteIds: [...surfacedNoteSet],
	};

	if (sections.length === 0) {
		return { text: null, nextState };
	}

	return {
		text: ['<magic-context harness="antigravity" slot="m1">', ...sections, "</magic-context>"].join(
			"\n\n",
		),
		nextState,
	};
}
