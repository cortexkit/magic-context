/**
 * Pi-side wrapper for the `ctx_search` tool.
 *
 * The core search logic in `unifiedSearch()` is harness-agnostic — it operates
 * over the shared SQLite store. The pi-plugin only needs to:
 *
 *   1. Translate the LLM-provided arguments into the search options shape.
 *   2. Resolve session ID and project identity from the Pi extension context.
 *   3. Format results for the LLM the same way the OpenCode plugin does.
 *
 * `ctx_expand` is now registered alongside (see `./ctx-expand.ts`) — Pi
 * sessions are JSONL files, but the shared `readSessionChunk` reads
 * via the `RawMessageProvider` registry, so Pi just registers its own
 * provider for the duration of an expand call.
 */

import type { ToolDefinition } from "@earendil-works/pi-coding-agent";
import { getLastCompartmentEndMessage } from "@magic-context/core/features/magic-context/compartment-storage";
import { getMemoriesByIds } from "@magic-context/core/features/magic-context/memory";
import {
	embedTextForProject,
	getProjectEmbeddingSnapshot,
} from "@magic-context/core/features/magic-context/memory/embedding";
import { withQueryEmbeddingDeadline } from "@magic-context/core/features/magic-context/memory/embedding-query-deadline";
import {
	directoryHasGitMetadata,
	resolveProjectIdentityForSession,
} from "@magic-context/core/features/magic-context/memory/project-identity";
import {
	createUnifiedSearchDiagnostics,
	formatSearchResults,
	parseIdShapedQuery,
	resolveMemoriesByIdsForSearch,
	unifiedSearch,
} from "@magic-context/core/features/magic-context/search";
import {
	createWorklineVisibility,
	resolveBoundWorkline,
} from "@magic-context/core/features/magic-context/session-worklines";
import type { ContextDatabase } from "@magic-context/core/features/magic-context/storage";
import { getVisibleMemoryIds } from "@magic-context/core/hooks/magic-context/inject-compartments";
import { CTX_SEARCH_DESCRIPTION } from "@magic-context/core/tools/ctx-search/constants";
import {
	parseSearchDateRange,
	SearchDateRangeError,
} from "@magic-context/core/tools/ctx-search/date-range";
import { unwrapImitatedReducedArgs } from "@magic-context/core/tools/unwrap-imitated-reduced-args";
import { type Static, Type } from "typebox";
import { subagentToolRefusal } from "../subagent-scope";

const DEFAULT_LIMIT = 10;

const ParamsSchema = Type.Object(
	{
		query: Type.Optional(
			Type.String({
				description:
					"A natural-language question carrying the exact terms you expect in the answer.",
			}),
		),
		limit: Type.Optional(
			Type.Number({
				description: "Maximum results (default 10).",
			}),
		),
		from: Type.Optional(
			Type.String({
				description: "Earliest date, YYYY-MM-DD (inclusive).",
			}),
		),
		to: Type.Optional(
			Type.String({
				description: "Latest date, YYYY-MM-DD (inclusive; default open).",
			}),
		),
		sources: Type.Optional(
			Type.Array(
				Type.Union([
					Type.Literal("memory"),
					Type.Literal("message"),
					Type.Literal("git_commit"),
					Type.Literal("primer"),
					Type.Literal("note"),
				]),
				{
					description:
						"Restrict to these sources; omitting it or passing [] searches every source.",
				},
			),
		),
	},
	{ additionalProperties: true },
);

type CtxSearchParams = Static<typeof ParamsSchema>;

function normalizeLimit(limit?: number): number {
	if (typeof limit !== "number" || !Number.isFinite(limit) || limit === 0)
		return DEFAULT_LIMIT;
	return Math.max(1, Math.floor(limit));
}

function normalizeSources(
	sources?: CtxSearchParams["sources"],
): CtxSearchParams["sources"] | undefined {
	if (sources === undefined || sources.length === 0) return undefined;
	return sources;
}

export interface CtxSearchToolDeps {
	db: ContextDatabase;
	/** When true (primary Pi entry only), a pi-subagents child session is refused. */
	denySubagentSessions?: boolean;
	ensureProjectRegistered?: (
		directory: string,
		db: ContextDatabase,
	) => Promise<void>;
	memoryEnabled?: boolean;
	embeddingEnabled?: boolean;
	gitCommitsEnabled?: boolean;
	rerankConnectionFile?: string;
	rerankConfig?: import("@magic-context/core/config/schema/magic-context").RerankConfig;
	/** Resolve a directory's project identity, allowing home only when user-level configuration enables it. */
	resolveProjectIdentity?: (directory: string) => string | undefined;
}

export function createCtxSearchTool(
	deps: CtxSearchToolDeps,
): ToolDefinition<typeof ParamsSchema> {
	const resolveProject =
		deps.resolveProjectIdentity ?? resolveProjectIdentityForSession;
	return {
		name: "ctx_search",
		label: "Magic Context: Search",
		description: CTX_SEARCH_DESCRIPTION,
		parameters: ParamsSchema,
		async execute(
			_toolCallId,
			params: CtxSearchParams,
			signal,
			_onUpdate,
			ctx,
		) {
			params = unwrapImitatedReducedArgs(params, ["query"], {
				query: "string",
				limit: "number",
				from: "string",
				to: "string",
				sources: {
					type: "array",
					items: "string",
					maxItems: 5,
					values: ["memory", "message", "git_commit", "primer", "note"],
				},
			});
			const query = params.query?.trim();
			if (!query) {
				return {
					content: [{ type: "text", text: "Error: 'query' is required." }],
					details: undefined,
					isError: true,
				};
			}
			let dateRange: ReturnType<typeof parseSearchDateRange>;
			try {
				dateRange = parseSearchDateRange(params.from, params.to);
			} catch (error) {
				if (!(error instanceof SearchDateRangeError)) throw error;
				return {
					content: [{ type: "text", text: `Error: ${error.message}` }],
					details: undefined,
					isError: true,
				};
			}

			const sessionId = ctx.sessionManager.getSessionId();
			const subagentRefusal = deps.denySubagentSessions
				? subagentToolRefusal(sessionId, ctx, "ctx_search")
				: undefined;
			if (subagentRefusal)
				return {
					content: [{ type: "text" as const, text: subagentRefusal }],
					details: undefined,
					isError: true,
				};
			const projectIdentity = resolveProject(ctx.cwd);
			if (!projectIdentity) {
				return {
					content: [
						{
							type: "text",
							text: "Error: Could not resolve project identity for search.",
						},
					],
					details: undefined,
					isError: true,
				};
			}
			await deps.ensureProjectRegistered?.(ctx.cwd, deps.db);
			const snapshot = getProjectEmbeddingSnapshot(projectIdentity);
			const memoryEnabled =
				snapshot?.features.memoryEnabled ?? deps.memoryEnabled;
			// Query embedding follows the provider alone; each lane applies its
			// own feature gate, and history search ignores `memory.enabled`.
			const embeddingEnabled = snapshot
				? snapshot.historyEnabled
				: deps.embeddingEnabled;
			const gitCommitsEnabled =
				snapshot?.gitCommitEnabled ?? deps.gitCommitsEnabled ?? false;

			// Start the live tail at ordinal 1 if nothing has been summarized.
			// Search only saved drops there, not the current prompt.
			const messageOrdinalCutoff = Math.max(
				0,
				getLastCompartmentEndMessage(deps.db, sessionId),
			);

			// Hard-filter memories already rendered in <session-history>.
			const visibleMemoryIds = getVisibleMemoryIds(deps.db, sessionId);
			const diagnostics = createUnifiedSearchDiagnostics();
			// A workline-bound session must not reach another lane's memories through
			// search either. Applied at each exit so the id-shaped, lexical and
			// semantic lanes are all covered; withheld ids are reported, never dropped.
			const boundWorkline = resolveBoundWorkline(projectIdentity, sessionId);
			const worklineVisible = boundWorkline
				? createWorklineVisibility(boundWorkline)
				: null;
			const withoutForeignWorklineMemories = <
				T extends { source: string; memoryId?: number },
			>(
				items: T[],
			): T[] => {
				if (!worklineVisible) return items;
				const memoryIds = items.flatMap((item) =>
					item.source === "memory" && typeof item.memoryId === "number"
						? [item.memoryId]
						: [],
				);
				if (memoryIds.length === 0) return items;
				const byId = new Map(
					getMemoriesByIds(deps.db, memoryIds).map((m) => [m.id, m]),
				);
				return items.filter((item) => {
					if (item.source !== "memory" || typeof item.memoryId !== "number")
						return true;
					const memory = byId.get(item.memoryId);
					if (!memory || worklineVisible(memory)) return true;
					diagnostics.withheldWorklineMemoryIds.push(item.memoryId);
					return false;
				});
			};

			// ID-shaped short-circuit (parity with OpenCode ctx_search): when the
			// whole query is one or more memory ids, bypass the lexical+semantic
			// lanes and look the ids up directly. If nothing resolves we fall
			// through to the normal lanes so a numeric query with no matching
			// memory still searches text.
			const idShape = parseIdShapedQuery(query);
			if (idShape && memoryEnabled) {
				const idResults = resolveMemoriesByIdsForSearch({
					db: deps.db,
					projectPath: projectIdentity,
					ids: idShape,
					limit: Math.max(normalizeLimit(params.limit), idShape.length),
					visibleMemoryIds,
					diagnostics,
					...dateRange,
				});
				const idResultsVisible =
					idResults === null ? null : withoutForeignWorklineMemories(idResults);
				if (
					idResultsVisible !== null ||
					diagnostics.suppressedVisibleMemoryIds.length > 0 ||
					diagnostics.withheldWorklineMemoryIds.length > 0
				) {
					return {
						content: [
							{
								type: "text",
								text: formatSearchResults(
									query,
									idResultsVisible ?? [],
									sessionId,
									diagnostics,
								),
							},
						],
						details: undefined,
					};
				}
			}

			let rerankSkipped = "";
			const results = await unifiedSearch(
				deps.db,
				sessionId,
				projectIdentity,
				query,
				{
					limit: normalizeLimit(params.limit),
					memoryEnabled,
					embeddingEnabled,
					embedQuery: async (text, signal) => {
						const result = await withQueryEmbeddingDeadline(
							(embeddingSignal) =>
								embedTextForProject(
									projectIdentity,
									text,
									embeddingSignal,
									"query",
								),
							signal,
						);
						return result?.vector ?? null;
					},
					isEmbeddingRuntimeEnabled: () => embeddingEnabled === true,
					maxMessageOrdinal: messageOrdinalCutoff,
					includeDroppedTailMessages: true,
					gitCommitsEnabled,
					sources: normalizeSources(params.sources),
					visibleMemoryIds,
					diagnostics,
					gitRepositoryAvailable: directoryHasGitMetadata(ctx.cwd),
					// Explicit agent search → literal-probe multi-query recall
					// (parity with OpenCode's ctx_search). Pi auto-search leaves
					// this off to protect its latency budget.
					explicitSearch: true,
					rerankConnectionFile: deps.rerankConnectionFile,
					rerankConfig: deps.rerankConfig,
					// A cancelled call stops building the history-chunk pool
					// between batches instead of finishing it for nobody.
					signal,
					onRerankSkipped: (line) => {
						rerankSkipped = line;
					},
					...dateRange,
				},
			);

			return {
				content: [
					{
						type: "text",
						text:
							formatSearchResults(
								query,
								withoutForeignWorklineMemories(results),
								sessionId,
								diagnostics,
							) + (rerankSkipped ? `\n${rerankSkipped}` : ""),
					},
				],
				details: undefined,
			};
		},
	};
}
