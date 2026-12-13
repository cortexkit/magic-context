/**
 * Pi-side wrapper for the `ctx_memory` tool.
 *
 * Action surface mirrors OpenCode's `packages/plugin/src/tools/ctx-memory/tools.ts`.
 * Two tiers of actions:
 *
 *  Primary (for any agent that can call ctx_memory):
 *    - write: insert a new memory (or no-op + bump seenCount on dedup hit)
 *    - update: rewrite a memory's content (recomputes normalized_hash + queues re-embed)
 *
 *  Dreamer-only (the dreamer curates the pool during its scheduled window):
 *    - archive: soft-delete a memory (status = 'archived'), optional reason
 *    - merge: combine N memories into one canonical, supersede the rest
 *    - get: look memories up by id
 *    - ctx_memory_list: list active memories for the current project through a separate tool
 *  (memory verification + classification are no longer tool actions — the verify
 *   and classify dreamer tasks apply them host-side from a manifest.)
 *
 * Allowlist gating mirrors OpenCode's `allowedActions` deps field. In OpenCode,
 * the dreamer subagent gets the full action surface because `toolContext.agent
 * === DREAMER_AGENT`. Pi has no agent identity inside child processes, so the
 * lean subagent extension registers ctx_memory_list only when the parent passes
 * `--magic-context-dreamer-actions`. Same effective behavior, different transport.
 *
 * Parity reference (OpenCode):
 *   - `tools/ctx-memory/types.ts` for action enum
 *   - `tools/ctx-memory/tools.ts` for handler logic
 *   - `plugin/tool-registry.ts` for the primary allowedActions (CTX_MEMORY_ACTIONS)
 *
 * Memories are project-scoped via `resolveProjectIdentity(ctx.cwd)` and stored
 * in the shared cortexkit DB, so a memory written from the pi-plugin is
 * immediately visible to OpenCode sessions on the same project (and vice
 * versa).
 */

import type { ToolDefinition } from "@earendil-works/pi-coding-agent";
import {
	curateCategoryForMemoryCategory,
	getActiveCurateCategory,
	getCurateCategoryScopeRefusal,
} from "@magic-context/core/features/magic-context/dreamer/curate-category-rotation";
import {
	assessCurateMutationSafety,
	recordCurateSafetyRefusal,
} from "@magic-context/core/features/magic-context/dreamer/curate-memory-safety";
import {
	archiveMemory,
	getMemoriesByIds,
	getMemoriesByProject,
	getMemoryByHash,
	getMemoryById,
	getNewestVisibleMemoryByCategory,
	hasMemoryClassifiedAtColumn,
	hasMemoryShareableColumn,
	insertMemory,
	type Memory,
	type MemoryCategory,
	mergeMemoryStats,
	saveEmbedding,
	supersededMemory,
	updateMemoryContent,
	updateMemorySeenCount,
	V2_MEMORY_CATEGORIES,
} from "@magic-context/core/features/magic-context/memory";
import {
	embedTextForProject,
	getProjectEmbeddingSnapshot,
} from "@magic-context/core/features/magic-context/memory/embedding";
import { invalidateMemory } from "@magic-context/core/features/magic-context/memory/embedding-cache";
import { foldFactIntoEntry } from "@magic-context/core/features/magic-context/memory/fold-into-entry";
import { computeNormalizedHash } from "@magic-context/core/features/magic-context/memory/normalize-hash";
import {
	normalizeStoredProjectPath,
	resolveProjectIdentityForSession,
	storedPathBelongsToIdentity,
} from "@magic-context/core/features/magic-context/memory/project-identity";
import {
	claimMemories,
	createWorklineEditPermission,
	createWorklineVisibility,
	recordMemoryAuthorship,
	resolveBoundWorkline,
	worklineOwningMemory,
} from "@magic-context/core/features/magic-context/session-worklines";
import { subagentToolRefusal } from "../subagent-scope";

/**
 * The one lane every memory belongs to, or null when they do not share a lane
 * (mixed lanes, or all shared). Uses the same ownership rules as visibility.
 */
function sharedWorklineOf(
	memories: Memory[],
	projectPath: string,
): string | null {
	const lanes = new Set(
		memories
			.map((memory) => worklineOwningMemory(projectPath, memory))
			.filter((lane): lane is string => lane !== null),
	);
	return lanes.size === 1 ? ([...lanes][0] ?? null) : null;
}

import {
	type ContextDatabase,
	queueMemoryMutation,
} from "@magic-context/core/features/magic-context/storage";
import {
	expandWorkspaceIdentitySetWithAliases,
	resolveStoredPathWorkspaceIdentity,
	resolveWorkspaceIdentitySet,
	resolveWorkspaceShareCategories,
	storedPathBelongsToWorkspace,
} from "@magic-context/core/features/magic-context/workspaces";
import { log } from "@magic-context/core/shared/logger";
import {
	CTX_MEMORY_DESCRIPTION,
	CTX_MEMORY_DREAMER_DESCRIPTION,
	CTX_MEMORY_LIST_DESCRIPTION,
} from "@magic-context/core/tools/ctx-memory/constants";
import { runImmediateTransaction } from "@magic-context/core/tools/ctx-memory/verification-recording";
import { unwrapImitatedReducedArgs } from "@magic-context/core/tools/unwrap-imitated-reduced-args";
import { type Static, Type } from "typebox";

const DEFAULT_LIST_LIMIT = 10;

// Primary agents write and rewrite memories. Archive, merge and get stay on the
// dreamer's registration (allowDreamerActions): consolidation is the dreamer's
// job, and an agent that needs a memory it cannot see asks ctx_search. `list`
// remains internal so ctx_memory_list can reuse the handler.
const DREAMER_ACTIONS = ["write", "update", "archive", "merge", "get"] as const;
const PRIMARY_ACTIONS = ["write", "update"] as const;
const ALL_ACTIONS = [...DREAMER_ACTIONS, "list"] as const;

const GET_MAX_IDS = 20;

/** The action enum a registration advertises: primary sessions get write/update only. */
function paramsShapeFor(actions: readonly string[]) {
	return {
		action: Type.Union(
			actions.map((a) => Type.Literal(a)),
			{ description: actions.join(" | ") },
		),
		content: Type.String({
			description: "Send on every call — the memory text for write and update.",
		}),
		// A string, not an enum: a session bound to a workline may use that
		// lane's own five category names. The accepted set is enforced in execute
		// (default five plus the caller's lane), so one schema serves every session.
		category: Type.String({
			description:
				"Send on every call — the fact's kind for write; on update, the memory's current category to keep it or a new one to recategorize. One of the five default categories (PROJECT_RULES, ARCHITECTURE, CONSTRAINTS, CONFIG_VALUES, NAMING) or, for a session bound to a workline, one of that workline's categories.",
		}),
		ids: Type.Array(Type.Number(), {
			description:
				"Send on every call — one id for update; write takes an empty list.",
		}),
		reason: Type.Optional(
			Type.String({
				description: "Why it is being archived (optional, dreamer only).",
			}),
		),
	};
}

const ParamsShape = paramsShapeFor(PRIMARY_ACTIONS);
const DreamerParamsShape = paramsShapeFor(DREAMER_ACTIONS);
const ListParamsSchema = Type.Object(
	{
		category: Type.Optional(
			Type.Union(
				V2_MEMORY_CATEGORIES.map((category) => Type.Literal(category)),
				{
					description: "Filter listed memories to this category (optional).",
				},
			),
		),
		limit: Type.Optional(
			Type.Number({ description: "Max results for list (default 10)." }),
		),
	},
	{ additionalProperties: true },
);
type CtxMemoryListParams = Static<typeof ListParamsSchema>;

const PrimaryParamsSchema = Type.Object(ParamsShape, {
	additionalProperties: true,
});
// The primary schema omits `limit`: it only sizes the list action, which primary
// agents cannot run (ctx_memory_list advertises it). `additionalProperties: true`
// keeps older calls that still carry `limit` valid. The dreamer schema keeps it.
const DreamerParamsSchema = Type.Object(
	{
		...DreamerParamsShape,
		limit: Type.Optional(
			Type.Number({
				description: "Max results for list (default 10).",
			}),
		),
		superseded_by: Type.Optional(
			Type.Number({
				description:
					"Active same-project/category memory that survives a curate consolidation",
			}),
		),
	},
	{ additionalProperties: true },
);

type CtxMemoryParams = Static<typeof DreamerParamsSchema>;

/** Reject invalid raw arguments before host coercion. */
function rejectInvalidMemoryArguments(args: unknown): void {
	if (args === null || typeof args !== "object") return;
	const record = args as Record<string, unknown>;
	if (record.content !== undefined && typeof record.content !== "string") {
		throw new Error("Error: 'content' must be a string.");
	}
	if (record.reason !== undefined && typeof record.reason !== "string") {
		throw new Error("Error: 'reason' must be a string.");
	}
	if (
		record.ids !== undefined &&
		(!Array.isArray(record.ids) ||
			record.ids.some(
				(id) => typeof id !== "number" || !Number.isSafeInteger(id) || id < 1,
			))
	) {
		throw new Error("Error: 'ids' must be an array of positive memory IDs.");
	}
}

function ok(text: string) {
	return { content: [{ type: "text" as const, text }], details: undefined };
}

function err(text: string) {
	return {
		content: [{ type: "text" as const, text }],
		details: undefined,
		isError: true,
	};
}

function normalizeLimit(limit?: number): number {
	if (typeof limit !== "number" || !Number.isFinite(limit) || limit === 0)
		return DEFAULT_LIST_LIMIT;
	return Math.max(1, Math.floor(limit));
}

function formatMemoryList(
	memories: Memory[],
	dateField: "createdAt" | "updatedAt" = "updatedAt",
): string {
	if (memories.length === 0) return "No active memories found.";

	const rows = memories.map((m) => ({
		id: String(m.id),
		category: m.category,
		status: m.status,
		verification: m.verificationStatus,
		timestamp: new Date(m[dateField]).toISOString(),
		content: m.content.replace(/\s+/g, " ").trim(),
	}));
	const headers = {
		id: "ID",
		category: "CATEGORY",
		status: "STATUS",
		verification: "VERIFY",
		timestamp: dateField === "createdAt" ? "CREATED" : "UPDATED",
		content: "CONTENT",
	};
	const widths = {
		id: Math.max(headers.id.length, ...rows.map((r) => r.id.length)),
		category: Math.max(
			headers.category.length,
			...rows.map((r) => r.category.length),
		),
		status: Math.max(
			headers.status.length,
			...rows.map((r) => r.status.length),
		),
		verification: Math.max(
			headers.verification.length,
			...rows.map((r) => r.verification.length),
		),
		timestamp: Math.max(
			headers.timestamp.length,
			...rows.map((r) => r.timestamp.length),
		),
	};
	const fmt = (r: (typeof rows)[number] | typeof headers) =>
		[
			r.id.padEnd(widths.id),
			r.category.padEnd(widths.category),
			r.status.padEnd(widths.status),
			r.verification.padEnd(widths.verification),
			r.timestamp.padEnd(widths.timestamp),
			r.content,
		].join(" | ");
	// `get` returns rows of any status; claim "active" only when every row is.
	const allActive = memories.every((memory) => memory.status === "active");
	return [
		`Found ${rows.length} ${allActive ? "active " : ""}${rows.length === 1 ? "memory" : "memories"}:`,
		"",
		fmt(headers),
		[
			"-".repeat(widths.id),
			"-".repeat(widths.category),
			"-".repeat(widths.status),
			"-".repeat(widths.verification),
			"-".repeat(widths.timestamp),
			"-------",
		].join("-+-"),
		...rows.map(fmt),
	].join("\n");
}

function isPrimaryMutableMemory(memory: Memory): boolean {
	return (
		(memory.status === "active" || memory.status === "permanent") &&
		memory.supersededByMemoryId === null
	);
}

function inactiveMemoryError(
	id: number,
	action: "updating" | "merging" | "archiving",
): string {
	return `Error: Memory with ID ${id} is archived or superseded; restore it before ${action}.`;
}

// Per-id not-found / not-visible wording. Sharing one message between the two
// states avoids an existence oracle for foreign memories — a caller that knows
// a memory is hidden by workspace share policy should not be able to
// distinguish "this id is foreign and not shared" from "this id does not
// exist" by reading the error text.
const getNotVisibleMessage = (id: number): string =>
	`id ${id}: not found or not visible from this project`;

function formatGetOutput(args: {
	requestedIds: number[];
	memoriesById: Map<number, Memory>;
}): string {
	// One table for every memory found, in the order asked, so the count line
	// and the header appear once and not once per id. Ids that gave nothing
	// follow the table, one per line.
	const found: Memory[] = [];
	const missing: string[] = [];
	for (const id of args.requestedIds) {
		const memory = args.memoriesById.get(id);
		if (memory) found.push(memory);
		else missing.push(getNotVisibleMessage(id));
	}
	const parts: string[] = [];
	if (found.length > 0) parts.push(formatMemoryList(found, "createdAt"));
	if (missing.length > 0) parts.push(missing.join("\n"));
	return parts.join("\n\n");
}

function updateMemoryContentInCurrentTransaction(
	db: ContextDatabase,
	memory: Memory,
	content: string,
	normalizedHash: string,
	category: MemoryCategory,
): void {
	db.prepare(
		"UPDATE memories SET content = ?, normalized_hash = ?, category = ?, updated_at = ? WHERE id = ?",
	).run(content, normalizedHash, category, Date.now(), memory.id);
	// The classify `shareable` verdict was scored against the OLD content; new
	// content invalidates it. Fail closed → private; the dreamer re-scores later.
	if (hasMemoryShareableColumn(db)) {
		db.prepare("UPDATE memories SET shareable = 0 WHERE id = ?").run(memory.id);
	}
	// Clear the classify marker so the changed fact is re-scored next classify run.
	if (hasMemoryClassifiedAtColumn(db)) {
		db.prepare("UPDATE memories SET classified_at = NULL WHERE id = ?").run(
			memory.id,
		);
	}
	db.prepare("DELETE FROM memory_embeddings WHERE memory_id = ?").run(
		memory.id,
	);
	invalidateMemory(memory.projectPath, memory.id);
}

function queueEmbedding(args: {
	deps: CtxMemoryToolDeps;
	projectIdentity: string;
	memoryId: number;
	content: string;
}) {
	const snapshot = getProjectEmbeddingSnapshot(args.projectIdentity);
	if (!snapshot?.enabled) return;
	void (async () => {
		try {
			const result = await embedTextForProject(
				args.projectIdentity,
				args.content,
			);
			if (!result) {
				log(
					`[magic-context-pi] embedding skipped for memory ${args.memoryId}: provider unavailable.`,
				);
				return;
			}
			saveEmbedding(args.deps.db, args.memoryId, result.vector, result.modelId);
			log(`[magic-context-pi] proactively embedded memory ${args.memoryId}.`);
		} catch (error) {
			log(
				`[magic-context-pi] embedding failed for memory ${args.memoryId}:`,
				error,
			);
		}
	})();
}

export interface CtxMemoryToolDeps {
	db: ContextDatabase;
	ensureProjectRegistered?: (
		directory: string,
		db: ContextDatabase,
	) => Promise<void>;
	memoryEnabled?: boolean;
	embeddingEnabled?: boolean;
	/** Resolve a directory's project identity, allowing home only when user-level configuration enables it. */
	resolveProjectIdentity?: (directory: string) => string | undefined;
	/** `memory.fold_into_category_entry` for the calling session's current project. */
	resolveFoldIntoCategoryEntry?: (directory: string) => boolean;
	/** Called after a fold so every session sharing the DB re-renders m[0]. */
	invalidateFoldedEntry?: (projectPath: string) => void;
	/** When true, Curate-only execution fields and guards are enabled. The separate
	 *  ctx_memory_list registration uses this mode to reuse the list handler. */
	allowDreamerActions?: boolean;
	/** When true (primary Pi entry only), a pi-subagents child session is refused. */
	denySubagentSessions?: boolean;
}

export function createCtxMemoryTool(
	deps: CtxMemoryToolDeps,
): ToolDefinition<typeof PrimaryParamsSchema | typeof DreamerParamsSchema> {
	const dreamerAllowed = deps.allowDreamerActions === true;
	const allowedActions: ReadonlySet<string> = dreamerAllowed
		? new Set<string>(ALL_ACTIONS)
		: new Set<string>(PRIMARY_ACTIONS);
	const resolveProject =
		deps.resolveProjectIdentity ?? resolveProjectIdentityForSession;
	return {
		name: "ctx_memory",
		label: "Magic Context: Memory",
		description: dreamerAllowed
			? CTX_MEMORY_DREAMER_DESCRIPTION
			: CTX_MEMORY_DESCRIPTION,
		parameters: dreamerAllowed ? DreamerParamsSchema : PrimaryParamsSchema,
		prepareArguments(args) {
			rejectInvalidMemoryArguments(args);
			return args as Static<
				typeof PrimaryParamsSchema | typeof DreamerParamsSchema
			>;
		},
		async execute(
			_toolCallId,
			params: CtxMemoryParams,
			_signal,
			_onUpdate,
			ctx,
		) {
			params = unwrapImitatedReducedArgs(params, ["action"], {
				action: { type: "enum", values: ALL_ACTIONS },
				content: "string",
				category: "string",
				ids: { type: "array", items: "number", maxItems: 100 },
				limit: "number",
				reason: "string",
				superseded_by: "number",
			});
			if (params.action === undefined) {
				return err("Error: Action 'undefined' is not allowed in this context.");
			}
			// Primary sessions may only write and rewrite. Consolidation (archive,
			// merge) and id lookups belong to the dreamer's registration.
			if (!allowedActions.has(params.action)) {
				return err(
					`Error: Action '${params.action}' is not allowed in this context.`,
				);
			}

			const projectIdentity = resolveProject(ctx.cwd);
			if (!projectIdentity) {
				return err(
					"Error: Could not resolve project identity for memory action.",
				);
			}
			const sessionId = ctx.sessionManager.getSessionId();
			// Refuse a subagent before this call writes anything (registration included).
			const subagentRefusal = deps.denySubagentSessions
				? subagentToolRefusal(sessionId, ctx, "ctx_memory")
				: undefined;
			if (subagentRefusal) return err(subagentRefusal);
			await deps.ensureProjectRegistered?.(ctx.cwd, deps.db);
			const activeCurateCategory = dreamerAllowed
				? getActiveCurateCategory(deps.db, projectIdentity)
				: null;
			if (activeCurateCategory) {
				const usesCategory = ["write", "update", "merge", "list"].includes(
					params.action,
				);
				const usesIds = ["update", "archive", "merge", "get"].includes(
					params.action,
				);
				const usesSuccessor =
					params.action === "update" || params.action === "archive";
				const scopeRefusal = getCurateCategoryScopeRefusal({
					scope: activeCurateCategory,
					action: params.action,
					requestedCategory: usesCategory ? params.category : undefined,
					ids: usesIds
						? [
								...(params.ids ?? []),
								...(usesSuccessor && Number.isInteger(params.superseded_by)
									? [params.superseded_by as number]
									: []),
							]
						: [],
					categoryForId: (id) => {
						const category = getMemoryById(deps.db, id)?.category;
						return category ? curateCategoryForMemoryCategory(category) : null;
					},
				});
				if (scopeRefusal) return err(scopeRefusal);
			}
			const workspaceIdentitySet = resolveWorkspaceIdentitySet(
				deps.db,
				projectIdentity,
			);
			const expandedWorkspace = expandWorkspaceIdentitySetWithAliases(
				deps.db,
				workspaceIdentitySet.identities,
			);
			const workspaceVisibleIdentities =
				workspaceIdentitySet.identities.length > 1
					? expandedWorkspace.expandedIdentities
					: workspaceIdentitySet.identities;
			const targetIdentityForStoredPath = (rawProjectPath: string) =>
				workspaceIdentitySet.identities.length > 1
					? (resolveStoredPathWorkspaceIdentity(
							rawProjectPath,
							workspaceIdentitySet.identities,
							expandedWorkspace.canonicalIdentityByStoredPath,
						) ?? normalizeStoredProjectPath(rawProjectPath))
					: normalizeStoredProjectPath(rawProjectPath);
			// The workspace's share-category policy matches the render path.
			// null means there is no workspace filter; a workspaced caller gets
			// an explicit list where [] shares no foreign categories.
			const toolShareCategories =
				workspaceIdentitySet.identities.length > 1
					? resolveWorkspaceShareCategories(deps.db, projectIdentity)
					: null;
			// Visibility is the READ contract: own memories are visible in every
			// category, while foreign workspace memories are visible only in
			// categories the workspace explicitly shares. Mutations by primary
			// agents use memoryOwnedByTool below so shared visibility never
			// grants write access to another project.
			const memoryVisibleToTool = (memory: Memory): boolean => {
				if (workspaceIdentitySet.identities.length <= 1) {
					return storedPathBelongsToIdentity(
						memory.projectPath,
						projectIdentity,
					);
				}
				if (
					!storedPathBelongsToWorkspace(
						memory.projectPath,
						workspaceIdentitySet.identities,
						workspaceVisibleIdentities,
						expandedWorkspace.canonicalIdentityByStoredPath,
					)
				) {
					return false;
				}
				const isOwn =
					targetIdentityForStoredPath(memory.projectPath) === projectIdentity;
				if (isOwn) return true;
				return toolShareCategories?.includes(memory.category) ?? false;
			};
			const memoryOwnedByTool = (memory: Memory): boolean =>
				workspaceIdentitySet.identities.length > 1
					? targetIdentityForStoredPath(memory.projectPath) === projectIdentity
					: storedPathBelongsToIdentity(memory.projectPath, projectIdentity);
			const snapshot = getProjectEmbeddingSnapshot(projectIdentity);
			if (
				snapshot
					? !snapshot.features.memoryEnabled
					: deps.memoryEnabled === false
			) {
				return err(
					snapshot?.memoryDisabledReason ??
						"Cross-session memory is disabled for this project.",
				);
			}
			// The categories this session may write: the default five, plus its own
			// lane's five when it is bound to a workline.
			const boundWorklineForCategories = dreamerAllowed
				? null
				: resolveBoundWorkline(projectIdentity, sessionId);
			const acceptedCategories = new Set<string>([
				...V2_MEMORY_CATEGORIES,
				...(boundWorklineForCategories?.workline.categories ?? []),
			]);
			const categoryRefusal = (category: string): string | null =>
				acceptedCategories.has(category)
					? null
					: `Error: Unknown category '${category}'. Use one of: ${[...acceptedCategories].join(", ")}.`;
			let curateSuccessor: Memory | null = null;
			if (
				dreamerAllowed &&
				(params.action === "archive" || params.action === "update")
			) {
				const verdict = params.action;
				const ids = params.ids;
				const content = params.content?.trim();
				const validShape =
					ids &&
					ids.length > 0 &&
					ids.every(Number.isInteger) &&
					(verdict !== "update" || (ids.length === 1 && Boolean(content)));
				if (validShape) {
					const uniqueIds = [...new Set(ids)];
					const memories = uniqueIds.map((id) => getMemoryById(deps.db, id));
					if (
						memories.every((memory) => memory && memoryVisibleToTool(memory))
					) {
						curateSuccessor = Number.isInteger(params.superseded_by)
							? getMemoryById(deps.db, params.superseded_by as number)
							: null;
						const refusals = memories.flatMap((memory) => {
							if (!memory) return [];
							const refusal = assessCurateMutationSafety({
								memory,
								verdict,
								reason: params.reason,
								replacementContent: content,
								successor: curateSuccessor,
								projectIdentity: (candidate) =>
									targetIdentityForStoredPath(candidate.projectPath),
							});
							return refusal ? [refusal] : [];
						});
						if (refusals.length > 0) {
							let refused = 0;
							for (const refusal of refusals) {
								refused = recordCurateSafetyRefusal(sessionId, refusal);
							}
							const memoryIds = refusals
								.map((refusal) => refusal.memoryId)
								.join(", ");
							const reasons = [
								...new Set(refusals.map((refusal) => refusal.reason)),
							].join(",");
							return ok(
								`Skipped ${verdict} for memory [ID: ${memoryIds}]: curate safety refusal (${reasons}); refused=${refused}.`,
							);
						}
					}
				}
			}

			if (params.action === "write") {
				const content = params.content?.trim();
				if (!content)
					return err("Error: 'content' is required when action is 'write'.");

				const rawCategory = params.category;
				if (!rawCategory) {
					return err("Error: 'category' is required when action is 'write'.");
				}
				const writeCategoryRefusal = categoryRefusal(rawCategory);
				if (writeCategoryRefusal) return err(writeCategoryRefusal);

				const existing = getMemoryByHash(
					deps.db,
					projectIdentity,
					rawCategory,
					computeNormalizedHash(content),
				);
				// A duplicate owned by another lane is not this session's to see: naming
				// its id would be an existence oracle for a hidden memory.
				const existingVisible =
					existing && !dreamerAllowed
						? (() => {
								const bound = resolveBoundWorkline(projectIdentity, sessionId);
								return !bound || createWorklineVisibility(bound)(existing);
							})()
						: Boolean(existing);
				if (existing && existingVisible) {
					updateMemorySeenCount(deps.db, existing.id);
					return ok(
						`Memory already exists [ID: ${existing.id}] in ${rawCategory} (seen count incremented).`,
					);
				}

				if (existing && !existingVisible) {
					return err(
						"Error: A memory with this content already exists in this project but is not visible from this workline.",
					);
				}
				// Projects kept to one entry per category: the write joins the
				// newest entry of its category that this session may see, instead of
				// becoming a row of its own. Dreamer actions keep inserting: curate and
				// merge manage rows by id and need one row per fact.
				const foldIntoCategoryEntry =
					!dreamerAllowed &&
					(deps.resolveFoldIntoCategoryEntry?.(ctx.cwd) ?? false);
				if (foldIntoCategoryEntry) {
					const bound = resolveBoundWorkline(projectIdentity, sessionId);
					// Folding appends to a row a lane may own, which decides who can see
					// the appended fact afterwards. A lane-bound session may only write
					// into an entry its lane OWNS (claim or authorship), never into a
					// shared one — that would publish its fact to every lane. An unbound
					// session is the mirror image: it may only fold into an entry NO lane
					// owns, because folding into a lane's row would file a project-level
					// fact inside that lane, where no other lane can read it.
					const foldTargetOwnedBy = (m: {
						id: number;
						sourceSessionId: string | null;
					}) => {
						const owner = worklineOwningMemory(projectIdentity, m);
						return bound ? owner === bound.name : owner === null;
					};
					const foldTarget = getNewestVisibleMemoryByCategory(
						deps.db,
						projectIdentity,
						rawCategory,
						foldTargetOwnedBy,
					);
					if (foldTarget) {
						const foldedId =
							foldFactIntoEntry(
								deps.db,
								foldTarget,
								projectIdentity,
								rawCategory,
								content,
							) ?? foldTarget.id;
						queueEmbedding({
							deps,
							projectIdentity,
							memoryId: foldedId,
							content: getMemoryById(deps.db, foldedId)?.content ?? content,
						});
						if (boundWorklineForCategories) {
							recordMemoryAuthorship({
								projectPath: projectIdentity,
								sessionId,
							});
						}
						// The mutation log surfaces the change in <memory-updates>; the
						// epoch bump makes sessions in OTHER processes re-render too.
						deps.invalidateFoldedEntry?.(projectIdentity);
						return ok(
							`Appended to memory [ID: ${foldedId}] in ${rawCategory} (fold_into_category_entry).`,
						);
					}
				}
				const memory = insertMemory(deps.db, {
					projectPath: projectIdentity,
					category: rawCategory,
					content,
					sourceSessionId: sessionId,
					sourceType: dreamerAllowed ? "dreamer" : "agent",
				});

				queueEmbedding({ deps, projectIdentity, memoryId: memory.id, content });
				// Do NOT invalidate the m[0]/m[1] cache here. An additive write is a
				// supersede-delta operation: it surfaces in m[1] via the maxMemoryId
				// watermark (renderM1 reads memories with id > cachedM0MaxMemoryId) on
				// the next cache-busting pass, WITHOUT busting m[0]. Clearing the cache
				// re-materialized m[0] for every session (the call was global over
				// session_meta), defeating the whole additive/non-additive split and
				// busting unrelated projects. Matches OpenCode's write path, which
				// likewise does no cache invalidation.
				// Ownership is pinned to the lane this session is on now, so leaving or
				// changing lanes later does not turn this memory shared.
				if (boundWorklineForCategories) {
					recordMemoryAuthorship({
						projectPath: projectIdentity,
						sessionId,
					});
				}
				return ok(`Saved memory [ID: ${memory.id}] in ${rawCategory}.`);
			}

			if (params.action === "list") {
				const limit = normalizeLimit(params.limit);
				const filtered = getMemoriesByProject(deps.db, projectIdentity);
				const category = params.category;
				const filtered2 = activeCurateCategory
					? filtered.filter(
							(memory) =>
								curateCategoryForMemoryCategory(memory.category) ===
								activeCurateCategory,
						)
					: category
						? filtered.filter((memory) => memory.category === category)
						: filtered;
				return ok(formatMemoryList(filtered2.slice(0, limit)));
			}

			if (params.action === "get") {
				const getIds = params.ids;
				if (!getIds || getIds.length === 0 || !getIds.every(Number.isInteger)) {
					return err(
						"Error: 'ids' must contain at least one integer memory ID when action is 'get'.",
					);
				}
				if (getIds.length > GET_MAX_IDS) {
					return err(
						`Error: 'ids' must contain at most ${GET_MAX_IDS} memory IDs when action is 'get' (got ${getIds.length}).`,
					);
				}
				// De-dupe while preserving first-seen order so the output lists
				// each requested id exactly once and never reflects a row twice.
				const uniqueIds = [...new Set(getIds)];
				const fetched = getMemoriesByIds(deps.db, uniqueIds);
				const memoriesById = new Map<number, Memory>(
					fetched
						.filter((memory) => memoryVisibleToTool(memory))
						.map((memory) => [memory.id, memory]),
				);
				return ok(
					formatGetOutput({
						requestedIds: uniqueIds,
						memoriesById,
					}),
				);
			}

			if (params.action === "update") {
				const updateIds = params.ids;
				if (updateIds?.length !== 1 || !updateIds.every(Number.isInteger)) {
					return err(
						"Error: 'ids' must contain exactly one integer memory ID when action is 'update'.",
					);
				}
				const updateId = updateIds[0];
				const content = params.content?.trim();
				if (!content) {
					return err("Error: 'content' is required when action is 'update'.");
				}

				const memory = getMemoryById(deps.db, updateId);
				// A primary session may rewrite only what it owns AND what its workline
				// lets it see: a lane must not edit another lane's memory by id.
				const boundWorkline = dreamerAllowed
					? null
					: resolveBoundWorkline(projectIdentity, sessionId);
				const worklineAllows = (candidate: Memory): boolean =>
					createWorklineEditPermission(
						projectIdentity,
						boundWorkline,
					)(candidate);
				const updateAllowed = memory
					? dreamerAllowed
						? memoryVisibleToTool(memory)
						: memoryOwnedByTool(memory) && worklineAllows(memory)
					: false;
				if (!memory || !updateAllowed) {
					return err(`Error: Memory with ID ${updateId} was not found.`);
				}
				if (!dreamerAllowed && !isPrimaryMutableMemory(memory)) {
					return err(inactiveMemoryError(updateId, "updating"));
				}

				const normalizedHash = computeNormalizedHash(content);
				const targetCategory = params.category ?? memory.category;
				const updateCategoryRefusal = categoryRefusal(targetCategory);
				if (updateCategoryRefusal) return err(updateCategoryRefusal);
				const targetIdentity = targetIdentityForStoredPath(memory.projectPath);
				const duplicate = getMemoryByHash(
					deps.db,
					targetIdentity,
					targetCategory,
					normalizedHash,
				);
				if (duplicate && duplicate.id !== memory.id) {
					return err(
						`Error: Memory content already exists as ID ${duplicate.id}; merge or archive duplicates instead.`,
					);
				}

				runImmediateTransaction(deps.db, () => {
					updateMemoryContentInCurrentTransaction(
						deps.db,
						memory,
						content,
						normalizedHash,
						targetCategory,
					);
					queueMemoryMutation(deps.db, {
						projectPath: targetIdentity,
						mutationType: "update",
						targetMemoryId: memory.id,
						category: targetCategory,
						newContent: content,
					});
				});
				queueEmbedding({
					deps,
					projectIdentity: targetIdentity,
					memoryId: memory.id,
					content,
				});
				return ok(`Updated memory [ID: ${memory.id}] in ${targetCategory}.`);
			}

			if (params.action === "merge") {
				const ids = params.ids;
				if (!ids || ids.length < 2 || !ids.every(Number.isInteger)) {
					return err(
						"Error: 'ids' must include at least two integer memory IDs when action is 'merge'.",
					);
				}
				if (new Set(ids).size !== ids.length) {
					return err(
						"Error: 'ids' must include at least two distinct memory IDs when action is 'merge'.",
					);
				}

				const content = params.content?.trim();
				if (!content) {
					return err("Error: 'content' is required when action is 'merge'.");
				}

				const sourceMemories = ids
					.map((id) => getMemoryById(deps.db, id))
					.filter((memory): memory is Memory => Boolean(memory));
				if (sourceMemories.length !== ids.length) {
					return err("Error: One or more source memories were not found.");
				}

				// Cross-identity consolidation is a DREAMER-ONLY capability: each
				// source is superseded under ITS OWN project identity with a
				// per-project supersede-delta row (see the supersede loop below),
				// so every affected project's m[1] reconciles correctly. But
				// `merge` is in the primary action set too, and a primary agent
				// must not reach into ANOTHER project's memories — mirror
				// update/archive ownership (parity with OpenCode).
				if (!dreamerAllowed) {
					const foreign = sourceMemories.find(
						(memory) => !memoryOwnedByTool(memory),
					);
					if (foreign) {
						return err(`Error: Memory with ID ${foreign.id} was not found.`);
					}
					const inactive = sourceMemories.find(
						(memory) => !isPrimaryMutableMemory(memory),
					);
					if (inactive) {
						return err(inactiveMemoryError(inactive.id, "merging"));
					}
				} else if (workspaceIdentitySet.identities.length > 1) {
					// The dreamer keeps cross-PROJECT merge power (#5971) OUTSIDE a
					// workspace, but INSIDE a workspace per-category sharing is the
					// user's explicit privacy boundary the dreamer honors too: a
					// foreign member's memory in a non-shared category is off-limits.
					// memoryVisibleToTool already encodes own→true,
					// foreign-shared→true, else→false. (Parity with OpenCode D1.)
					const blocked = sourceMemories.find(
						(memory) => !memoryVisibleToTool(memory),
					);
					if (blocked) {
						return err(
							`Error: Memory with ID ${blocked.id} is in a category not shared with this workspace member and cannot be merged.`,
						);
					}
				}

				// A fact has exactly one category. If sources span categories they
				// are NOT genuine duplicates — one is miscategorized; archive the
				// redundant one instead. Merging across categories silently destroys
				// a distinct fact, so reject it structurally (not a prompt rule).
				const sourceCategories = new Set(
					sourceMemories.map((memory) => memory.category),
				);
				if (sourceCategories.size > 1) {
					return err(
						`Error: Cannot merge memories from different categories (${[...sourceCategories].join(", ")}). If they are genuine duplicates, one is miscategorized — archive the redundant one instead of merging across categories.`,
					);
				}

				// Schema-validated literal union — no runtime re-check needed.
				const requestedCategoryTyped: MemoryCategory | undefined =
					params.category;
				const fallbackCategory = sourceMemories[0]?.category;
				const category: MemoryCategory | undefined =
					requestedCategoryTyped ?? fallbackCategory;
				if (!category) {
					return err(
						"Error: A valid category is required when action is 'merge'.",
					);
				}

				const normalizedHash = computeNormalizedHash(content);
				const duplicate = getMemoryByHash(
					deps.db,
					projectIdentity,
					category,
					normalizedHash,
				);
				const canonicalExisting =
					duplicate && ids.includes(duplicate.id) ? duplicate : null;
				if (duplicate && !canonicalExisting) {
					return err(
						`Error: Memory content already exists as ID ${duplicate.id}; update or archive existing duplicates instead.`,
					);
				}

				// Aggregate stats from all source memories.
				// A merge across two lanes would put both lanes' private facts into one
				// row, which can belong to only one lane — the other lane's fact would
				// leak, or vanish from its own lane. Refuse; each lane curates its own.
				if (dreamerAllowed) {
					const lanesOfSources = new Set(
						sourceMemories.map((memory) =>
							worklineOwningMemory(projectIdentity, memory),
						),
					);
					// A shared source belongs to every lane, so it cannot become one
					// lane's private row: merging it with a lane-owned source would hide
					// the shared fact from every other lane.
					const laneOwned = [...lanesOfSources].filter(
						(lane): lane is string => lane !== null,
					);
					if (laneOwned.length > 1) {
						return err(
							`Error: Cannot merge memories from different worklines ([${laneOwned.join(", ")}): the merged memory could belong to only one of them. Merge within a workline, or claim the sources into one first.`,
						);
					}
					if (laneOwned.length === 1 && lanesOfSources.has(null)) {
						return err(
							"Error: Cannot merge a shared memory into a workline's memory: the merged row could belong to only one lane, which would hide the shared fact from every other lane. Keep them separate.",
						);
					}
				}
				const mergedSeenCount = sourceMemories.reduce(
					(sum, memory) => sum + memory.seenCount,
					0,
				);
				const mergedRetrievalCount = sourceMemories.reduce(
					(sum, memory) => sum + memory.retrievalCount,
					0,
				);
				// `mergedFrom` is JSON-stringified in the DB. Flatten any prior
				// merge chains so the lineage stays accurate when merging
				// already-merged memories. Mirrors OpenCode's parity construction
				// at packages/plugin/src/tools/ctx-memory/tools.ts:381-405.
				const mergedFromIds = Array.from(
					new Set(
						sourceMemories.flatMap((memory) => {
							let parsed: unknown[] = [];
							try {
								parsed = memory.mergedFrom ? JSON.parse(memory.mergedFrom) : [];
							} catch {
								parsed = [];
							}
							const priorIds = Array.isArray(parsed)
								? parsed.filter(
										(value): value is number => typeof value === "number",
									)
								: [];
							return [memory.id, ...priorIds];
						}),
					),
				).sort((left, right) => left - right);
				const mergedFrom = JSON.stringify(mergedFromIds);
				const mergedStatus: "active" | "permanent" = sourceMemories.some(
					(memory) => memory.status === "permanent",
				)
					? "permanent"
					: "active";

				let canonicalMemory!: Memory;
				deps.db
					.transaction(() => {
						let canonicalContentChanged = false;
						if (canonicalExisting) {
							// One of the source memories already has the merged content.
							// Update it in place to absorb stats from the others.
							canonicalMemory = canonicalExisting;
							canonicalContentChanged =
								canonicalMemory.content !== content ||
								canonicalMemory.normalizedHash !== normalizedHash;
							if (canonicalContentChanged) {
								updateMemoryContent(
									deps.db,
									canonicalMemory.id,
									content,
									normalizedHash,
								);
							}
						} else {
							// Insert a fresh canonical memory with the merged content.
							canonicalMemory = insertMemory(deps.db, {
								projectPath: projectIdentity,
								category,
								content,
								sourceSessionId: sessionId,
								sourceType: dreamerAllowed ? "dreamer" : "agent",
							});
						}

						mergeMemoryStats(
							deps.db,
							canonicalMemory.id,
							mergedSeenCount,
							mergedRetrievalCount,
							mergedFrom,
							mergedStatus,
						);

						for (const memory of sourceMemories) {
							if (memory.id === canonicalMemory.id) {
								continue;
							}
							supersededMemory(deps.db, memory.id, canonicalMemory.id);
							queueMemoryMutation(deps.db, {
								// Normalize the stored path to the resolved identity
								// before queueing — the render-side mutation-log reader
								// matches exact project_path, and OpenCode + dashboard
								// both normalize first. A legacy raw filesystem path here
								// would write a row that normalized git:/dir: sessions
								// never read (the supersede delta would silently vanish).
								projectPath: normalizeStoredProjectPath(memory.projectPath),
								mutationType: "superseded",
								targetMemoryId: memory.id,
								supersededById: canonicalMemory.id,
							});
						}

						if (canonicalExisting && canonicalContentChanged) {
							queueMemoryMutation(deps.db, {
								projectPath: normalizeStoredProjectPath(
									canonicalMemory.projectPath,
								),
								mutationType: "update",
								targetMemoryId: canonicalMemory.id,
								category,
								newContent: content,
							});
						}
					})
					.immediate();

				queueEmbedding({
					deps,
					projectIdentity,
					memoryId: canonicalMemory.id,
					content,
				});
				const supersededIds = sourceMemories
					.map((memory) => memory.id)
					.filter((id) => id !== canonicalMemory.id);
				// The canonical memory is written under this (short-lived dreamer)
				// session id, so ownership by author binding would make it shared —
				// exposing a lane's private fact to every other lane. When all sources
				// belonged to one lane, the canonical memory is claimed into it.
				const inheritedLane = sharedWorklineOf(sourceMemories, projectIdentity);
				if (inheritedLane) {
					claimMemories({
						projectPath: projectIdentity,
						sessionId,
						ids: [canonicalMemory.id],
						workline: inheritedLane,
					});
				}
				return ok(
					`Merged memories [${ids.join(", ")}] into canonical memory [ID: ${canonicalMemory.id}] in ${category}; superseded [${supersededIds.join(", ")}].`,
				);
			}

			if (params.action === "archive") {
				const rawArchiveIds = params.ids;
				if (
					!rawArchiveIds ||
					rawArchiveIds.length === 0 ||
					!rawArchiveIds.every(Number.isInteger)
				) {
					return err(
						"Error: 'ids' must contain at least one integer memory ID when action is 'archive'.",
					);
				}
				// De-dupe (first-seen order): `ids:[42,42]` archives once.
				const archiveIds = [...new Set(rawArchiveIds)];
				// Validate the whole batch BEFORE mutating so a typo'd id can't
				// half-archive a batch (all-or-nothing, matching the transaction).
				for (const memoryId of archiveIds) {
					const memory = getMemoryById(deps.db, memoryId);
					const archiveAllowed = memory
						? dreamerAllowed
							? memoryVisibleToTool(memory)
							: memoryOwnedByTool(memory)
						: false;
					if (!memory || !archiveAllowed) {
						return err(`Error: Memory with ID ${memoryId} was not found.`);
					}
					if (!dreamerAllowed && !isPrimaryMutableMemory(memory)) {
						// Match update/merge: once a primary caller archived or
						// superseded a memory, re-archiving it should stop with the same
						// friendly inactive-memory error instead of rewriting it.
						return err(inactiveMemoryError(memoryId, "archiving"));
					}
				}
				const targets = archiveIds.map((memoryId) => {
					const memory = getMemoryById(deps.db, memoryId);
					if (!memory)
						throw new Error(`validated memory ${memoryId} disappeared`);
					return {
						memoryId,
						projectIdentity: targetIdentityForStoredPath(memory.projectPath),
					};
				});
				runImmediateTransaction(deps.db, () => {
					for (const target of targets) {
						archiveMemory(deps.db, target.memoryId, params.reason);
						if (dreamerAllowed && curateSuccessor) {
							supersededMemory(deps.db, target.memoryId, curateSuccessor.id);
							queueMemoryMutation(deps.db, {
								projectPath: target.projectIdentity,
								mutationType: "superseded",
								targetMemoryId: target.memoryId,
								supersededById: curateSuccessor.id,
							});
						} else {
							queueMemoryMutation(deps.db, {
								projectPath: target.projectIdentity,
								mutationType: "archive",
								targetMemoryId: target.memoryId,
							});
						}
					}
				});
				const reasonSuffix = params.reason ? ` (${params.reason})` : "";
				const idList = archiveIds.join(", ");
				const plural = archiveIds.length > 1 ? "memories" : "memory";
				return ok(`Archived ${plural} [ID: ${idList}]${reasonSuffix}.`);
			}

			return err("Error: Unknown action.");
		},
	};
}

export function createCtxMemoryListTool(
	deps: CtxMemoryToolDeps,
): ToolDefinition<typeof ListParamsSchema> {
	const memoryTool = createCtxMemoryTool({
		...deps,
		allowDreamerActions: true,
	});
	return {
		name: "ctx_memory_list",
		label: "Magic Context: Memory List",
		description: CTX_MEMORY_LIST_DESCRIPTION,
		parameters: ListParamsSchema,
		async execute(
			toolCallId,
			params: CtxMemoryListParams,
			signal,
			onUpdate,
			ctx,
		) {
			return memoryTool.execute(
				toolCallId,
				{ ...params, action: "list" } as never,
				signal,
				onUpdate,
				ctx,
			);
		},
	};
}
