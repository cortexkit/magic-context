import { type ToolDefinition, tool } from "@opencode-ai/plugin";
import { DREAMER_AGENT } from "../../agents/dreamer";
import {
    curateCategoryForMemoryCategory,
    getActiveCurateCategory,
    getCurateCategoryScopeRefusal,
} from "../../features/magic-context/dreamer/curate-category-rotation";
import {
    assessCurateMutationSafety,
    curateSafetyRefusalsForMemory,
    recordCurateSafetyRefusal,
} from "../../features/magic-context/dreamer/curate-memory-safety";
import {
    archiveMemory,
    CATEGORY_PRIORITY,
    clearMemoryVerifications,
    getMemoriesByIds,
    getMemoryByHash,
    getMemoryById,
    getNewestVisibleMemoryByCategory,
    insertMemoryIdempotent,
    type Memory,
    type MemoryCategory,
    mergeMemoryStats,
    saveEmbeddingIfHashMatches,
    supersededMemory,
    updateMemorySeenCount,
    V2_MEMORY_CATEGORIES,
} from "../../features/magic-context/memory";
import {
    embedTextForProject,
    enqueueShadowEmbeddingItems,
    getProjectEmbeddingSnapshot,
} from "../../features/magic-context/memory/embedding";
import { invalidateMemory } from "../../features/magic-context/memory/embedding-cache";
import { foldFactIntoEntry } from "../../features/magic-context/memory/fold-into-entry";
import { createMemoryVisibilityPolicy } from "../../features/magic-context/memory/memory-visibility";
import { computeNormalizedHash } from "../../features/magic-context/memory/normalize-hash";
import { describeUnresolvedProjectIdentity } from "../../features/magic-context/memory/project-identity";
import {
    getMemoriesForList,
    hasMemoryClassifiedAtColumn,
    hasMemoryShareableColumn,
} from "../../features/magic-context/memory/storage-memory";
import {
    claimMemories,
    createWorklineEditPermission,
    createWorklineVisibility,
    recordMemoryAuthorship,
    resolveBoundWorkline,
    worklineOwningMemory,
} from "../../features/magic-context/session-worklines";
import {
    normalizeStoredProjectPath,
    queueMemoryMutation,
} from "../../features/magic-context/storage";
import {
    projectNeedsSingleStoreMigration,
    renderSingleStoreMigrationRequiredRefusal,
} from "../../hooks/magic-context/single-store-refusal";
import { sessionLog } from "../../shared/logger";
import { unwrapImitatedReducedArgs } from "../unwrap-imitated-reduced-args";
import {
    CTX_MEMORY_CURATE_TOOL_NAME,
    CTX_MEMORY_DESCRIPTION,
    CTX_MEMORY_DREAMER_DESCRIPTION,
    CTX_MEMORY_LIST_DESCRIPTION,
    CTX_MEMORY_LIST_TOOL_NAME,
    CTX_MEMORY_PRIMARY_ACTIONS,
    CTX_MEMORY_TOOL_NAME,
    DEFAULT_SEARCH_LIMIT,
} from "./constants";

import {
    CTX_MEMORY_ACTIONS,
    CTX_MEMORY_DREAMER_ACTIONS,
    type CtxMemoryAction,
    type CtxMemoryArgs,
    type CtxMemoryToolDeps,
} from "./types";
import { runImmediateTransaction } from "./verification-recording";

export { CTX_MEMORY_LIGHT_DESCRIPTION } from "../light-descriptions";

const MEMORY_CATEGORIES = new Set<string>(CATEGORY_PRIORITY);

function isMemoryCategory(value: string): value is MemoryCategory {
    return MEMORY_CATEGORIES.has(value) || WORKLINE_CATEGORY_PATTERN.test(value);
}

/** A workline's category name: UPPER_SNAKE_CASE like the default categories. */
const WORKLINE_CATEGORY_PATTERN = /^[A-Z][A-Z0-9_]{0,47}$/;

function normalizeLimit(limit?: number): number {
    if (typeof limit !== "number" || !Number.isFinite(limit) || limit === 0) {
        return DEFAULT_SEARCH_LIMIT;
    }

    return Math.max(1, Math.floor(limit));
}

// When a caller omits `allowedActions`, fall back
// to the least-privileged set instead of the dreamer's full action list. The
// only production caller (`tool-registry.ts`) passes the primary set
// (`CTX_MEMORY_PRIMARY_ACTIONS`: write + update) explicitly, and dreamer child
// sessions are gated by the runtime `toolContext.agent === DREAMER_AGENT` check
// below — they bypass `allowedActions` entirely. A future caller that forgets
// the field would otherwise have let primary agents run the dreamer-only
// `list`; fail-closed default prevents that class of regression.
function getAllowedActions(deps: CtxMemoryToolDeps): [CtxMemoryAction, ...CtxMemoryAction[]] {
    // Primary agents write and rewrite only; consolidation is the dreamer's job.
    const allowed = deps.allowedActions?.length ? deps.allowedActions : CTX_MEMORY_PRIMARY_ACTIONS;
    return [...allowed] as [CtxMemoryAction, ...CtxMemoryAction[]];
}

function normalizeCategory(category?: string): string | undefined {
    const trimmed = category?.trim();
    return trimmed ? trimmed : undefined;
}

function formatMemoryList(
    memories: Memory[],
    dateField: "createdAt" | "updatedAt" = "updatedAt",
): string {
    if (memories.length === 0) {
        return "No active memories found.";
    }

    const rows = memories.map((memory) => ({
        id: String(memory.id),
        category: memory.category,
        status: memory.status,
        verification: memory.verificationStatus,
        timestamp: new Date(memory[dateField]).toISOString(),
        content: memory.content.replace(/\s+/g, " ").trim(),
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
        id: Math.max(headers.id.length, ...rows.map((row) => row.id.length)),
        category: Math.max(headers.category.length, ...rows.map((row) => row.category.length)),
        status: Math.max(headers.status.length, ...rows.map((row) => row.status.length)),
        verification: Math.max(
            headers.verification.length,
            ...rows.map((row) => row.verification.length),
        ),
        timestamp: Math.max(headers.timestamp.length, ...rows.map((row) => row.timestamp.length)),
    };
    const formatRow = (row: (typeof rows)[number] | typeof headers) =>
        [
            row.id.padEnd(widths.id),
            row.category.padEnd(widths.category),
            row.status.padEnd(widths.status),
            row.verification.padEnd(widths.verification),
            row.timestamp.padEnd(widths.timestamp),
            row.content,
        ].join(" | ");

    // `get` returns rows of any status, so the header only claims "active" when it is true
    // of every row; the STATUS column carries the rest.
    const allActive = memories.every((memory) => memory.status === "active");
    return [
        `Found ${rows.length} ${allActive ? "active " : ""}${rows.length === 1 ? "memory" : "memories"}:`,
        "",
        formatRow(headers),
        [
            "-".repeat(widths.id),
            "-".repeat(widths.category),
            "-".repeat(widths.status),
            "-".repeat(widths.verification),
            "-".repeat(widths.timestamp),
            "-------",
        ].join("-+-"),
        ...rows.map(formatRow),
    ].join("\n");
}

// Per-id not-found / not-visible wording. Sharing one message between the two
// states avoids an existence oracle for foreign memories — a caller that knows
// a memory is hidden by workspace share policy should not be able to
// distinguish "this id is foreign and not shared" from "this id does not
// exist" by reading the error text.
const GET_NOT_VISIBLE_MESSAGE = (id: number): string =>
    `id ${id}: not found or not visible from this project`;

const GET_MAX_IDS = 20;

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
        else missing.push(GET_NOT_VISIBLE_MESSAGE(id));
    }
    const parts: string[] = [];
    if (found.length > 0) parts.push(formatMemoryList(found, "createdAt"));
    if (missing.length > 0) parts.push(missing.join("\n"));
    return parts.join("\n\n");
}

function queueMemoryEmbedding(args: {
    deps: CtxMemoryToolDeps;
    sessionId: string;
    projectPath: string;
    memoryId: number;
    content: string;
}): void {
    const snapshot = getProjectEmbeddingSnapshot(args.projectPath);
    if (!snapshot?.enabled) {
        return;
    }

    const normalizedHash = computeNormalizedHash(args.content);
    void (async () => {
        const result = await embedTextForProject(args.projectPath, args.content);
        if (!result) {
            sessionLog(
                args.sessionId,
                `memory embedding skipped for memory ${args.memoryId}: provider unavailable or embedding generation failed.`,
            );
            return;
        }

        const saved = saveEmbeddingIfHashMatches(
            args.deps.db,
            args.memoryId,
            result.vector,
            result.modelId,
            normalizedHash,
        );
        if (!saved) {
            sessionLog(
                args.sessionId,
                `memory embedding skipped for memory ${args.memoryId}: content changed before the embedding finished.`,
            );
            return;
        }

        enqueueShadowEmbeddingItems(args.projectPath, "memory", [String(args.memoryId)]);
        sessionLog(args.sessionId, `proactively embedded memory ${args.memoryId}.`);
    })().catch((error: unknown) => {
        sessionLog(args.sessionId, `memory embedding failed for memory ${args.memoryId}:`, error);
    });
}

function getValidatedCategory(
    category: string | undefined,
    accepted: ReadonlySet<string>,
    confined = true,
): MemoryCategory | null {
    const trimmedCategory = category?.trim();

    if (!trimmedCategory) {
        return null;
    }

    if (!isMemoryCategory(trimmedCategory)) {
        return null;
    }

    // A workline category is writable only by a session bound to a lane naming
    // it; the dreamer, which maintains every lane, is not confined.
    if (confined && !accepted.has(trimmedCategory)) {
        return null;
    }

    return trimmedCategory;
}

/**
 * The categories a session may write. A bound session: the default twelve plus
 * its lane's five. An unbound session: the default twelve only. Never "anything":
 * the set is smallest where identity is weakest, so a call with no directory or
 * session cannot smuggle a lane category in.
 */
function acceptedCategoriesFor(
    projectPath: string | undefined,
    sessionId: string | undefined,
): ReadonlySet<string> {
    if (!projectPath || !sessionId) return MEMORY_CATEGORIES;
    const bound = resolveBoundWorkline(projectPath, sessionId);
    if (!bound) return MEMORY_CATEGORIES;
    return new Set([...MEMORY_CATEGORIES, ...bound.workline.categories]);
}

/**
 * Whether a caller is confined to `accepted`. The dreamer maintains every lane
 * and has none of its own, so it may write any category (it is gated by the
 * runtime agent check before any action runs).
 */
/** The lanes the memories belong to, one entry per distinct lane (shared memories add none). */
function sharedWorklineLanes(
    canonicalProjectPath: string,
    memories: Array<{
        id: number;
        sourceSessionId: string | null;
        projectPath: string;
    }>,
): Set<string> {
    // Only sources filed under the canonical's own identity can lend it a lane.
    return new Set(
        memories
            .filter((memory) => memory.projectPath === canonicalProjectPath)
            .map((memory) => worklineOwningMemory(memory.projectPath, memory))
            .filter((lane): lane is string => lane !== null),
    );
}

/** The lane every memory belongs to, when they all share exactly one; else null. */
function sharedWorklineOf(
    canonicalProjectPath: string,
    memories: Array<{
        id: number;
        sourceSessionId: string | null;
        projectPath: string;
    }>,
): string | null {
    // Only sources filed under the canonical's own identity can lend it a lane.
    const lanes = new Set(
        memories
            .filter((memory) => memory.projectPath === canonicalProjectPath)
            .map((memory) => worklineOwningMemory(memory.projectPath, memory))
            .filter((lane): lane is string => lane !== null),
    );
    return lanes.size === 1 ? ([...lanes][0] ?? null) : null;
}

function confinedToAccepted(toolContext: { agent?: string }): boolean {
    return toolContext.agent !== DREAMER_AGENT;
}

function getDisabledMessage(): string {
    return "Cross-session memory is disabled for this project.";
}

function getSourceType(deps: CtxMemoryToolDeps) {
    return deps.sourceType ?? "agent";
}

function requestRustMemorySync(deps: CtxMemoryToolDeps, sessionId: string): void {
    try {
        deps.rustToolBackends?.memorySync?.(sessionId);
    } catch (error) {
        sessionLog(sessionId, "rust memory sync trigger failed (ignored):", error);
    }
}

interface MemoryProjectPathRow {
    project_path: string;
}

function projectPathForMemoryId(db: CtxMemoryToolDeps["db"], id: number): string | null {
    const row = db.prepare("SELECT project_path FROM memories WHERE id = ?").get(id) as
        | MemoryProjectPathRow
        | undefined;
    return row?.project_path ?? null;
}

function projectIdentityForStoredPath(rawProjectPath: string): string {
    return normalizeStoredProjectPath(rawProjectPath);
}

function preflightCurateMutation(args: {
    db: CtxMemoryToolDeps["db"];
    params: CtxMemoryArgs;
    sessionId: string;
    toolName: string;
}): { skip: string | null; successor: Memory | null } {
    const { params } = args;
    if (params.action !== "archive" && params.action !== "update") {
        return { skip: null, successor: null };
    }

    const ids = params.ids;
    const content = params.content?.trim();
    if (
        !ids ||
        ids.length === 0 ||
        !ids.every(Number.isInteger) ||
        (params.action === "update" && (ids.length !== 1 || !content))
    ) {
        return { skip: null, successor: null };
    }

    const uniqueIds = [...new Set(ids)];
    const memories = uniqueIds.map((id) => getMemoryById(args.db, id));
    if (memories.some((memory) => !memory)) {
        return { skip: null, successor: null };
    }

    const successor = Number.isInteger(params.superseded_by)
        ? getMemoryById(args.db, params.superseded_by as number)
        : null;
    const refusals = memories.flatMap((memory) => {
        if (!memory) return [];
        const refusal = assessCurateMutationSafety({
            memory,
            verdict: params.action as "archive" | "update",
            reason: params.reason,
            replacementContent: content,
            successor,
            projectIdentity: (candidate) => projectIdentityForStoredPath(candidate.projectPath),
        });
        return refusal ? [refusal] : [];
    });
    if (refusals.length === 0) return { skip: null, successor };

    let refused = 0;
    let steer = false;
    const leaveAlone: number[] = [];
    for (const refusal of refusals) {
        refused = recordCurateSafetyRefusal(args.sessionId, refusal);
        if (curateSafetyRefusalsForMemory(args.sessionId, refusal.memoryId) >= 3) {
            leaveAlone.push(refusal.memoryId);
        } else if (
            args.toolName === CTX_MEMORY_TOOL_NAME &&
            params.superseded_by === undefined &&
            (refusal.reason === "missing-active-same-category-successor" ||
                refusal.reason === "content-loss")
        ) {
            steer = true;
        }
    }
    const memoryIds = refusals.map((refusal) => refusal.memoryId).join(", ");
    const reasons = [...new Set(refusals.map((refusal) => refusal.reason))].join(",");
    const guidance = [
        ...(steer
            ? [`Use ${CTX_MEMORY_CURATE_TOOL_NAME} to name the survivor with superseded_by.`]
            : []),
        ...leaveAlone.map(
            (id) => `Memory [ID: ${id}] is left as it is for this run. Do not try it again.`,
        ),
    ];
    return {
        skip: [
            `Skipped ${params.action} for memory [ID: ${memoryIds}]: curate safety refusal (${reasons}); refused=${refused}.`,
            ...guidance,
        ].join("\n"),
        successor,
    };
}

function isPrimaryMutableMemory(memory: Memory): boolean {
    return (
        (memory.status === "active" || memory.status === "permanent") &&
        memory.supersededByMemoryId === null
    );
}

function inactiveMemoryError(id: number, action: "updating" | "merging" | "archiving"): string {
    return `Error: Memory with ID ${id} is archived or superseded; restore it before ${action}.`;
}

function isUniqueConstraintError(error: unknown): boolean {
    if (!(error instanceof Error)) {
        return false;
    }
    const code = "code" in error ? (error as { code?: unknown }).code : undefined;
    if (code === "SQLITE_CONSTRAINT_UNIQUE") {
        return true;
    }
    // bun:sqlite sets SQLITE_CONSTRAINT_UNIQUE; node:sqlite may omit or remap
    // the code. sqlite3_errmsg text is stable across adapters.
    return /UNIQUE constraint failed/i.test(error.message);
}

const DUPLICATE_MEMORY_ERROR = (id: number): string =>
    `Error: Memory content already exists as ID ${id}; merge or archive duplicates instead.`;

function updateMemoryContentInCurrentTransaction(
    db: CtxMemoryToolDeps["db"],
    memory: Memory,
    content: string,
    normalizedHash: string,
    targetCategory: MemoryCategory = memory.category,
): void {
    db.prepare(
        "UPDATE memories SET content = ?, category = ?, normalized_hash = ?, updated_at = ? WHERE id = ?",
    ).run(content, targetCategory, normalizedHash, Date.now(), memory.id);
    // The classify `shareable` verdict was scored against the OLD content; new
    // content invalidates it. Fail closed → private; the dreamer re-scores later.
    if (hasMemoryShareableColumn(db)) {
        db.prepare("UPDATE memories SET shareable = 0 WHERE id = ?").run(memory.id);
    }
    // Clear the classify marker so the changed fact is re-scored on the next
    // classify run (importance/scope were judged against the old content).
    if (hasMemoryClassifiedAtColumn(db)) {
        db.prepare("UPDATE memories SET classified_at = NULL WHERE id = ?").run(memory.id);
    }
    db.prepare("DELETE FROM memory_embeddings WHERE memory_id = ?").run(memory.id);
    clearMemoryVerifications(db, memory.id);
    invalidateMemory(memory.projectPath, memory.id);
}

const ctxMemoryArgsShape = {
    // Advertise only primary actions (write/update). The dreamer's curate tool
    // (ctx_memory_curate) widens the enum with its own shape; this one stays
    // narrow because the schema is what the model sees. The internal list action
    // stays unpublished here and is reused by ctx_memory_list.
    action: tool.schema.enum([...CTX_MEMORY_PRIMARY_ACTIONS]).describe("write | update"),
    content: tool.schema
        .string()
        .describe("Send on every call — the memory text for write and update."),
    // A string, not an enum: a session may name its own categories through a
    // workline. The accepted set (default five plus the caller's lane) is enforced
    // when the action runs, so one schema serves every session.
    category: tool.schema
        .string()
        .describe(
            "Send on every call — the fact's kind for write; on update, the memory's current category to keep or a new one to recategorize. One of the five default categories (PROJECT_RULES, ARCHITECTURE, CONSTRAINTS, CONFIG_VALUES, NAMING) or one of the session's workline categories.",
        ),
    ids: tool.schema
        .array(tool.schema.number())
        .describe("Send on every call — one id for update; write takes an empty list."),
    reason: tool.schema
        .string()
        .optional()
        .describe("Why it is being archived (optional; archive is a dreamer-only action)."),
};
const ctxMemoryListArgsShape = {
    category: tool.schema
        .string()
        .optional()
        .describe("Filter listed memories to this category (optional)."),
    limit: tool.schema.number().optional().describe("Max results for list (default 10)."),
};

// The host gives all agents the same schema for a tool id. Curate has a
// separate id so it can name a successor without changing primary tools, and
// it advertises the full consolidation surface (archive/merge/get).
const ctxMemoryCurateArgsShape = {
    ...ctxMemoryArgsShape,
    action: tool.schema
        .enum([...CTX_MEMORY_ACTIONS])
        .describe("write | update | archive | merge | get"),
    superseded_by: tool.schema
        .number()
        .optional()
        .describe(
            "ID of the active memory in the same project and category that keeps the information.",
        ),
};

const ctxMemoryArgsSchema = tool.schema
    .object({
        ...ctxMemoryArgsShape,
        superseded_by: ctxMemoryCurateArgsShape.superseded_by,
        // `limit` only sizes the internal list action, which primary agents cannot
        // run; ctx_memory_list advertises it. It stays validated here so the list
        // tool's forwarded value and older calls that still carry it keep parsing.
        limit: tool.schema.number().optional(),
    })
    .passthrough();

function createCtxMemoryTool(
    deps: CtxMemoryToolDeps,
    toolName = CTX_MEMORY_TOOL_NAME,
): ToolDefinition {
    const allowedActions = getAllowedActions(deps);
    // Curate (the dreamer's registration) parses against its own full schema so
    // archive/merge/get validate; the primary registration parses the narrow one.
    const isCurate = toolName === CTX_MEMORY_CURATE_TOOL_NAME;
    const argsShape = isCurate ? ctxMemoryCurateArgsShape : ctxMemoryArgsShape;
    const argsSchema = isCurate
        ? tool.schema
              .object({
                  ...ctxMemoryCurateArgsShape,
                  limit: tool.schema.number().optional(),
              })
              .passthrough()
        : ctxMemoryArgsSchema;

    return tool({
        description: isCurate ? CTX_MEMORY_DREAMER_DESCRIPTION : CTX_MEMORY_DESCRIPTION,
        args: argsShape,
        async execute(rawArgs: CtxMemoryArgs, toolContext) {
            const parsedArgs = argsSchema.safeParse(rawArgs);
            let args = (parsedArgs.success ? parsedArgs.data : rawArgs) as CtxMemoryArgs;
            args = unwrapImitatedReducedArgs(args, ["action"], {
                action: { type: "enum", values: CTX_MEMORY_DREAMER_ACTIONS },
                content: "string",
                category: { type: "enum", values: V2_MEMORY_CATEGORIES },
                ids: { type: "array", items: "number", maxItems: 100 },
                limit: "number",
                reason: "string",
                superseded_by: "number",
            });
            if (
                args.action === undefined ||
                (toolContext.agent !== DREAMER_AGENT && !allowedActions.includes(args.action))
            ) {
                return `Error: Action '${args.action}' is not allowed in this context.`;
            }

            // Resolve the session's actual project from `toolContext.directory`
            // each call. OpenCode's top-level `ctx.directory` (the launch dir)
            // can differ from the session's working directory when the user
            // runs `opencode -s <id>` from outside the project.
            const projectPath = deps.resolveProjectPath(toolContext.directory);
            if (!projectPath) {
                return `Error: Could not resolve project identity for memory action: ${describeUnresolvedProjectIdentity(toolContext.directory)}`;
            }
            await deps.ensureProjectRegistered?.(toolContext.directory, deps.db);
            const activeCurateCategory =
                toolContext.agent === DREAMER_AGENT
                    ? getActiveCurateCategory(deps.db, projectPath)
                    : null;
            if (activeCurateCategory) {
                const usesCategory = ["write", "update", "merge", "list"].includes(args.action);
                const usesIds = ["update", "archive", "merge", "get"].includes(args.action);
                const usesSuccessor = args.action === "update" || args.action === "archive";
                const scopeRefusal = getCurateCategoryScopeRefusal({
                    scope: activeCurateCategory,
                    action: args.action,
                    requestedCategory: usesCategory ? args.category : undefined,
                    ids: usesIds
                        ? [
                              ...(args.ids ?? []),
                              ...(usesSuccessor && Number.isInteger(args.superseded_by)
                                  ? [args.superseded_by as number]
                                  : []),
                          ]
                        : [],
                    categoryForId: (id) => {
                        const category = getMemoryById(deps.db, id)?.category;
                        return category ? curateCategoryForMemoryCategory(category) : null;
                    },
                });
                if (scopeRefusal) return scopeRefusal;
            }
            const curatePreflight =
                toolContext.agent === DREAMER_AGENT
                    ? preflightCurateMutation({
                          db: deps.db,
                          params: args,
                          sessionId: toolContext.sessionID,
                          toolName,
                      })
                    : { skip: null, successor: null };
            if (curatePreflight.skip) return curatePreflight.skip;

            const visibility = createMemoryVisibilityPolicy(deps.db, projectPath);

            if (projectNeedsSingleStoreMigration(deps.db, projectPath)) {
                return renderSingleStoreMigrationRequiredRefusal();
            }
            // Visibility is the READ contract: own memories are visible in every
            // category, while foreign workspace memories are visible only in
            // categories the workspace explicitly shares. Mutations by primary
            // agents use memoryOwnedByTool so shared visibility never grants
            // write access to another project. Both predicates come from the
            // shared policy the Rust-mode facade uses, so the two surfaces
            // cannot drift apart on who may read or edit what.
            const targetIdentityForStoredPath = (rawProjectPath: string): string =>
                visibility.identityFor(rawProjectPath);
            const memoryVisibleToTool = (memory: Memory): boolean => visibility.visible(memory);
            const memoryOwnedByTool = (memory: Memory): boolean => visibility.owned(memory);
            const embeddingSnapshot = getProjectEmbeddingSnapshot(projectPath);
            if (
                embeddingSnapshot
                    ? !embeddingSnapshot.features.memoryEnabled
                    : deps.memoryEnabled === false
            ) {
                return embeddingSnapshot?.memoryDisabledReason ?? getDisabledMessage();
            }

            if (args.action === "write") {
                const content = args.content?.trim();
                if (!content) {
                    return "Error: 'content' is required when action is 'write'.";
                }

                const rawCategory = args.category?.trim();
                if (!rawCategory) {
                    return "Error: 'category' is required when action is 'write'.";
                }

                const accepted = acceptedCategoriesFor(
                    deps.resolveProjectPath(toolContext.directory),
                    toolContext.sessionID,
                );
                const category = getValidatedCategory(
                    rawCategory,
                    accepted,
                    confinedToAccepted(toolContext),
                );
                if (!category) {
                    return `Error: Unknown memory category '${rawCategory}'. Use one of: ${[...accepted].join(", ")}.`;
                }

                const existingMemory = getMemoryByHash(
                    deps.db,
                    projectPath,
                    category,
                    computeNormalizedHash(content),
                );
                // A memory owned by another lane is invisible to this caller, so
                // its id must not leak through the duplicate probe either (Pi
                // refuses the same way).
                // The dreamer manages every lane and is never bound; a primary
                // session is bound or unbound as the store says.
                const boundForWrite = confinedToAccepted(toolContext)
                    ? resolveBoundWorkline(projectPath, toolContext.sessionID)
                    : null;
                if (
                    existingMemory &&
                    boundForWrite &&
                    !createWorklineVisibility(boundForWrite)(existingMemory)
                ) {
                    return `Error: a memory with this content already exists in ${category} but is not visible to workline '${boundForWrite.name}'; nothing was written. Rewrite it from this lane's point of view, or ask the other lane to release it.`;
                }
                if (existingMemory) {
                    updateMemorySeenCount(deps.db, existingMemory.id);
                    requestRustMemorySync(deps, toolContext.sessionID);
                    return `Memory already exists [ID: ${existingMemory.id}] in ${category} (seen count incremented).`;
                }

                // Projects kept to one entry per category: the write joins the
                // newest entry of its category that this session may see instead
                // of becoming a row of its own. Dreamer actions keep inserting.
                if (
                    deps.foldIntoCategoryEntry?.(toolContext.directory) &&
                    toolContext.agent !== DREAMER_AGENT
                ) {
                    // A lane-bound session folds only into an entry its lane OWNS,
                    // never a shared one (that would publish its fact to every
                    // lane). An unbound session is the mirror image: only into an
                    // entry no lane owns, or the fact would be filed inside
                    // someone else's lane, invisible to every other lane.
                    const foldTargetOwnedBy = (m: {
                        id: number;
                        sourceSessionId: string | null;
                    }) => {
                        const owner = worklineOwningMemory(projectPath, m);
                        return boundForWrite ? owner === boundForWrite.name : owner === null;
                    };
                    const foldTarget = getNewestVisibleMemoryByCategory(
                        deps.db,
                        projectPath,
                        category,
                        foldTargetOwnedBy,
                    );
                    if (foldTarget) {
                        foldFactIntoEntry(deps.db, foldTarget, projectPath, category, content);
                        requestRustMemorySync(deps, toolContext.sessionID);
                        return `Appended to memory [ID: ${foldTarget.id}] in ${category} (fold_into_category_entry).`;
                    }
                }

                const insertResult = insertMemoryIdempotent(deps.db, {
                    projectPath: projectPath,
                    category,
                    content,
                    sourceSessionId: toolContext.sessionID,
                    sourceType:
                        toolContext.agent === DREAMER_AGENT ? "dreamer" : getSourceType(deps),
                });
                if (!insertResult.inserted) {
                    return `Memory already exists [ID: ${insertResult.memory.id}] in ${category} (seen count incremented).`;
                }

                // Ownership is pinned to the lane this session is on now, so
                // leaving or changing lanes later does not turn it shared.
                if (boundForWrite) {
                    recordMemoryAuthorship({ projectPath, sessionId: toolContext.sessionID });
                }

                queueMemoryEmbedding({
                    deps,
                    sessionId: toolContext.sessionID,
                    projectPath,
                    memoryId: insertResult.memory.id,
                    content,
                });
                requestRustMemorySync(deps, toolContext.sessionID);

                return `Saved memory [ID: ${insertResult.memory.id}] in ${category}.`;
            }

            if (args.action === "list") {
                const limit = normalizeLimit(args.limit);
                const category = normalizeCategory(args.category);
                const categories = activeCurateCategory
                    ? CATEGORY_PRIORITY.filter(
                          (value) =>
                              curateCategoryForMemoryCategory(value) === activeCurateCategory,
                      )
                    : category
                      ? [category]
                      : null;
                const memories = getMemoriesForList(deps.db, projectPath, categories, limit);

                return formatMemoryList(memories);
            }

            if (args.action === "get") {
                const getIds = args.ids;
                if (!getIds || getIds.length === 0 || !getIds.every(Number.isInteger)) {
                    return "Error: 'ids' must contain at least one integer memory ID when action is 'get'.";
                }
                if (getIds.length > GET_MAX_IDS) {
                    return `Error: 'ids' must contain at most ${GET_MAX_IDS} memory IDs when action is 'get' (got ${getIds.length}).`;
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
                return formatGetOutput({
                    requestedIds: uniqueIds,
                    memoriesById,
                });
            }

            if (args.action === "update") {
                const updateIds = args.ids;
                if (updateIds?.length !== 1 || !updateIds.every(Number.isInteger)) {
                    return "Error: 'ids' must contain exactly one integer memory ID when action is 'update'.";
                }
                const updateId = updateIds[0];

                const content = args.content?.trim();
                if (!content) {
                    return "Error: 'content' is required when action is 'update'.";
                }

                const rawProjectPath = projectPathForMemoryId(deps.db, updateId);
                const memory = getMemoryById(deps.db, updateId);
                const updateAllowed = memory
                    ? toolContext.agent === DREAMER_AGENT
                        ? memoryVisibleToTool(memory)
                        : memoryOwnedByTool(memory)
                    : false;
                // A lane must not edit another lane's memory by id (the refusal is
                // the not-found one so the id is not an existence oracle).
                const boundForUpdate =
                    memory && toolContext.agent !== DREAMER_AGENT
                        ? resolveBoundWorkline(projectPath, toolContext.sessionID)
                        : null;
                const laneAllows =
                    !memory ||
                    toolContext.agent === DREAMER_AGENT ||
                    createWorklineEditPermission(projectPath, boundForUpdate)(memory);
                if (!memory || !rawProjectPath || !updateAllowed || !laneAllows) {
                    return `Error: Memory with ID ${updateId} was not found.`;
                }
                if (toolContext.agent !== DREAMER_AGENT && !isPrimaryMutableMemory(memory)) {
                    return inactiveMemoryError(updateId, "updating");
                }

                const normalizedHash = computeNormalizedHash(content);
                // A recategorization is honoured only into a category this
                // caller may write; any other request is refused, never silently
                // dropped (Pi refuses the same way).
                let targetCategory: MemoryCategory = memory.category;
                const requestedCategory = args.category?.trim();
                if (requestedCategory && requestedCategory !== memory.category) {
                    const accepted = acceptedCategoriesFor(
                        deps.resolveProjectPath(toolContext.directory),
                        toolContext.sessionID,
                    );
                    const validated = getValidatedCategory(
                        requestedCategory,
                        accepted,
                        confinedToAccepted(toolContext),
                    );
                    if (!validated) {
                        return `Error: Unknown memory category '${requestedCategory}'. Use one of: ${[...accepted].join(", ")}.`;
                    }
                    targetCategory = validated;
                }
                // UNIQUE(project_path, category, normalized_hash) is on the
                // stored path, which UPDATE leaves unchanged (legacy raw paths
                // stay raw). Lookup with that same identity so a recategorize
                // collision returns the duplicate error instead of throwing.
                // Probe + write share one BEGIN IMMEDIATE so a concurrent insert
                // cannot slip in between; UNIQUE remains the friendly fallback.
                const projectIdentity = targetIdentityForStoredPath(rawProjectPath);
                let duplicateId: number | null = null;
                try {
                    runImmediateTransaction(deps.db, () => {
                        const duplicate = getMemoryByHash(
                            deps.db,
                            rawProjectPath,
                            targetCategory,
                            normalizedHash,
                        );
                        if (duplicate && duplicate.id !== memory.id) {
                            duplicateId = duplicate.id;
                            return;
                        }
                        updateMemoryContentInCurrentTransaction(
                            deps.db,
                            memory,
                            content,
                            normalizedHash,
                            targetCategory,
                        );
                        queueMemoryMutation(deps.db, {
                            projectPath: projectIdentity,
                            mutationType: "update",
                            targetMemoryId: memory.id,
                            category: targetCategory,
                            newContent: content,
                        });
                    });
                } catch (error) {
                    if (!isUniqueConstraintError(error)) {
                        throw error;
                    }
                    const raced = getMemoryByHash(
                        deps.db,
                        rawProjectPath,
                        targetCategory,
                        normalizedHash,
                    );
                    if (raced && raced.id !== memory.id) {
                        return DUPLICATE_MEMORY_ERROR(raced.id);
                    }
                    throw error;
                }
                if (duplicateId !== null) {
                    return DUPLICATE_MEMORY_ERROR(duplicateId);
                }
                queueMemoryEmbedding({
                    deps,
                    sessionId: toolContext.sessionID,
                    projectPath: projectIdentity,
                    memoryId: memory.id,
                    content,
                });
                requestRustMemorySync(deps, toolContext.sessionID);

                return `Updated memory [ID: ${memory.id}] in ${targetCategory}.`;
            }

            if (args.action === "merge") {
                const ids = args.ids;
                if (!ids || ids.length < 2 || !ids.every(Number.isInteger)) {
                    return "Error: 'ids' must include at least two integer memory IDs when action is 'merge'.";
                }
                if (new Set(ids).size !== ids.length) {
                    return "Error: 'ids' must include at least two distinct memory IDs when action is 'merge'.";
                }

                const content = args.content?.trim();
                if (!content) {
                    return "Error: 'content' is required when action is 'merge'.";
                }

                const sourceMemories = ids
                    .map((id) => getMemoryById(deps.db, id))
                    .filter((memory): memory is Memory => Boolean(memory));
                if (sourceMemories.length !== ids.length) {
                    return "Error: One or more source memories were not found.";
                }
                // Cross-identity consolidation is a DREAMER-ONLY capability: the
                // loop below supersedes each source under ITS OWN project identity
                // and queues a per-project supersede-delta row, so every affected
                // project's m[1] reconciles. `merge` is a dreamer action on both hosts,
                // but the code path is shared and a non-dreamer caller (any future
                // registration that widens the primary set) must not be able to reach
                // into ANOTHER project's memories. So mirror update/archive: a
                // non-dreamer caller may only merge memories that all belong to
                // its own resolved project. The dreamer keeps the cross-identity
                // path (see the "merging across identities" test).
                if (toolContext.agent !== DREAMER_AGENT) {
                    const foreign = sourceMemories.find((memory) => !memoryOwnedByTool(memory));
                    if (foreign) {
                        return `Error: Memory with ID ${foreign.id} was not found.`;
                    }
                    const inactive = sourceMemories.find(
                        (memory) => !isPrimaryMutableMemory(memory),
                    );
                    if (inactive) {
                        return inactiveMemoryError(inactive.id, "merging");
                    }
                } else if (visibility.workspaced) {
                    // The dreamer keeps its cross-PROJECT merge power (#5971) OUTSIDE
                    // a workspace (the branch above leaves non-workspace dreamer
                    // merges unrestricted). But INSIDE a workspace, per-category
                    // sharing is the user's explicit privacy boundary that even the
                    // system's own consolidation worker honors: a FOREIGN member's
                    // memory in a non-shared category (or a non-member project's
                    // memory) is off-limits. memoryVisibleToTool already encodes
                    // exactly that for the workspace case (own → true,
                    // foreign-shared-category → true, else → false).
                    const blocked = sourceMemories.find((memory) => !memoryVisibleToTool(memory));
                    if (blocked) {
                        return `Error: Memory with ID ${blocked.id} is in a category not shared with this workspace member and cannot be merged.`;
                    }
                }

                // A fact has exactly one category. If sources span categories they
                // are NOT genuine duplicates — one is miscategorized; archive the
                // redundant one instead. Merging across categories silently destroys
                // a distinct fact, so reject it structurally (not a prompt rule).
                const sourceCategories = new Set(sourceMemories.map((memory) => memory.category));
                if (sourceCategories.size > 1) {
                    return `Error: Cannot merge memories from different categories (${[...sourceCategories].join(", ")}). If they are genuine duplicates, one is miscategorized — archive the redundant one instead of merging across categories.`;
                }

                const category =
                    getValidatedCategory(
                        args.category,
                        acceptedCategoriesFor(
                            deps.resolveProjectPath(toolContext.directory),
                            toolContext.sessionID,
                        ),
                        confinedToAccepted(toolContext),
                    ) ??
                    sourceMemories[0]?.category ??
                    null;
                if (!category) {
                    return "Error: A valid category is required when action is 'merge'.";
                }

                const normalizedHash = computeNormalizedHash(content);

                const mergedFrom = JSON.stringify(
                    Array.from(
                        new Set(
                            sourceMemories.flatMap((memory) => {
                                let parsed: unknown[];
                                try {
                                    parsed = memory.mergedFrom ? JSON.parse(memory.mergedFrom) : [];
                                } catch {
                                    parsed = [];
                                }
                                return [
                                    memory.id,
                                    ...(Array.isArray(parsed)
                                        ? parsed.filter(
                                              (value): value is number => typeof value === "number",
                                          )
                                        : []),
                                ];
                            }),
                        ),
                    ).sort((left, right) => left - right),
                );
                // A merge across two lanes would put both lanes' private facts
                // into one row, which can belong to only one lane — the other
                // lane's fact would leak, or vanish from its own lane. Refuse.
                const lanesOfSources = new Set(
                    sharedWorklineLanes(
                        projectPath,
                        sourceMemories.map((memory) => ({
                            id: memory.id,
                            sourceSessionId: memory.sourceSessionId,
                            projectPath: memory.projectPath,
                        })),
                    ),
                );
                const laneOwnedSources = [...lanesOfSources];
                if (laneOwnedSources.length > 1) {
                    return `Error: Cannot merge memories from different worklines ([${laneOwnedSources.join(", ")}): the merged memory could belong to only one of them. Merge within a workline, or claim the sources into one first.`;
                }
                // A shared source belongs to every lane, so it cannot become one
                // lane's private row: merging it with a lane-owned source would hide
                // the shared fact from every other lane.
                if (
                    laneOwnedSources.length === 1 &&
                    sourceMemories.some(
                        (memory) =>
                            memory.projectPath === projectPath &&
                            worklineOwningMemory(memory.projectPath, memory) === null,
                    )
                ) {
                    return "Error: Cannot merge a shared memory into a workline's memory: the merged row could belong to only one lane, which would hide the shared fact from every other lane. Keep them separate.";
                }
                const mergedSeenCount = sourceMemories.reduce(
                    (sum, memory) => sum + memory.seenCount,
                    0,
                );
                const mergedRetrievalCount = sourceMemories.reduce(
                    (sum, memory) => sum + memory.retrievalCount,
                    0,
                );
                const mergedStatus = sourceMemories.some((memory) => memory.status === "permanent")
                    ? "permanent"
                    : "active";

                let mergeConflict: string | null = null;
                const canonicalMemory = runImmediateTransaction(deps.db, () => {
                    const lockedDuplicate = getMemoryByHash(
                        deps.db,
                        projectPath,
                        category,
                        normalizedHash,
                    );
                    const canonicalExisting =
                        lockedDuplicate && ids.includes(lockedDuplicate.id)
                            ? lockedDuplicate
                            : null;
                    if (lockedDuplicate && !canonicalExisting) {
                        mergeConflict = `Error: Memory content already exists as ID ${lockedDuplicate.id}; update or archive existing duplicates instead.`;
                        return null;
                    }

                    const nextCanonical =
                        canonicalExisting?.id != null
                            ? canonicalExisting
                            : insertMemoryIdempotent(deps.db, {
                                  projectPath: projectPath,
                                  category,
                                  content,
                                  sourceSessionId: toolContext.sessionID,
                                  sourceType:
                                      toolContext.agent === DREAMER_AGENT
                                          ? "dreamer"
                                          : getSourceType(deps),
                              }).memory;
                    const canonicalContentChanged =
                        nextCanonical.content !== content ||
                        nextCanonical.normalizedHash !== normalizedHash;

                    if (canonicalContentChanged) {
                        updateMemoryContentInCurrentTransaction(
                            deps.db,
                            nextCanonical,
                            content,
                            normalizedHash,
                        );
                    }

                    mergeMemoryStats(
                        deps.db,
                        nextCanonical.id,
                        mergedSeenCount,
                        mergedRetrievalCount,
                        mergedFrom,
                        mergedStatus,
                    );

                    for (const memory of sourceMemories) {
                        if (memory.id === nextCanonical.id) {
                            continue;
                        }
                        supersededMemory(deps.db, memory.id, nextCanonical.id);
                        queueMemoryMutation(deps.db, {
                            projectPath: projectIdentityForStoredPath(memory.projectPath),
                            mutationType: "superseded",
                            targetMemoryId: memory.id,
                            supersededById: nextCanonical.id,
                        });
                    }

                    if (canonicalExisting && canonicalContentChanged) {
                        queueMemoryMutation(deps.db, {
                            projectPath: projectIdentityForStoredPath(nextCanonical.projectPath),
                            mutationType: "update",
                            targetMemoryId: nextCanonical.id,
                            category,
                            newContent: content,
                        });
                    }

                    return nextCanonical;
                });
                if (mergeConflict || !canonicalMemory) {
                    return mergeConflict ?? "Error: Failed to merge memories.";
                }
                // A merge of one lane's memories keeps the canonical memory in that
                // lane, or it would be shared and leak to every lane. Sources are
                // resolved under their own project identity (the dreamer may merge
                // across identities); the claim lands under the canonical's.
                // Rows store the identity they were filed under verbatim; that is the
                // store key (never the mutation queue's normalized identity).
                const sourceLane = sharedWorklineOf(
                    canonicalMemory.projectPath,
                    sourceMemories.map((memory) => ({
                        id: memory.id,
                        sourceSessionId: memory.sourceSessionId,
                        projectPath: memory.projectPath,
                    })),
                );
                if (sourceLane) {
                    claimMemories({
                        projectPath: canonicalMemory.projectPath,
                        sessionId: toolContext.sessionID,
                        ids: [canonicalMemory.id],
                        workline: sourceLane,
                    });
                }

                queueMemoryEmbedding({
                    deps,
                    sessionId: toolContext.sessionID,
                    projectPath,
                    memoryId: canonicalMemory.id,
                    content,
                });
                requestRustMemorySync(deps, toolContext.sessionID);

                const supersededIds = sourceMemories
                    .map((memory) => memory.id)
                    .filter((id) => id !== canonicalMemory.id);
                return `Merged memories [${ids.join(", ")}] into canonical memory [ID: ${canonicalMemory.id}] in ${category}; superseded [${supersededIds.join(", ")}].`;
            }

            if (args.action === "archive") {
                const rawArchiveIds = args.ids;
                if (
                    !rawArchiveIds ||
                    rawArchiveIds.length === 0 ||
                    !rawArchiveIds.every(Number.isInteger)
                ) {
                    return "Error: 'ids' must contain at least one integer memory ID when action is 'archive'.";
                }
                // De-dupe (first-seen order) so `ids:[42,42]` archives once and
                // queues one mutation-log row instead of two.
                const archiveIds = [...new Set(rawArchiveIds)];

                // Validate the whole batch BEFORE mutating anything so a typo'd
                // id can't half-archive a batch (all-or-nothing, matching the
                // single-transaction write below).
                const targets: Array<{ memoryId: number; projectIdentity: string }> = [];
                for (const memoryId of archiveIds) {
                    const rawProjectPath = projectPathForMemoryId(deps.db, memoryId);
                    const memory = getMemoryById(deps.db, memoryId);
                    const archiveAllowed = memory
                        ? toolContext.agent === DREAMER_AGENT
                            ? memoryVisibleToTool(memory)
                            : memoryOwnedByTool(memory)
                        : false;
                    if (!memory || !rawProjectPath || !archiveAllowed) {
                        return `Error: Memory with ID ${memoryId} was not found.`;
                    }
                    if (toolContext.agent !== DREAMER_AGENT && !isPrimaryMutableMemory(memory)) {
                        // Mirror update/merge: once the primary agent archived or
                        // superseded this memory, re-archiving it should return the
                        // same friendly inactive-memory error instead of mutating it.
                        return inactiveMemoryError(memoryId, "archiving");
                    }
                    targets.push({
                        memoryId,
                        projectIdentity: targetIdentityForStoredPath(rawProjectPath),
                    });
                }

                runImmediateTransaction(deps.db, () => {
                    for (const target of targets) {
                        archiveMemory(deps.db, target.memoryId, args.reason);
                        if (toolContext.agent === DREAMER_AGENT && curatePreflight.successor) {
                            supersededMemory(
                                deps.db,
                                target.memoryId,
                                curatePreflight.successor.id,
                            );
                            queueMemoryMutation(deps.db, {
                                projectPath: target.projectIdentity,
                                mutationType: "superseded",
                                targetMemoryId: target.memoryId,
                                supersededById: curatePreflight.successor.id,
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
                requestRustMemorySync(deps, toolContext.sessionID);
                const idList = targets.map((t) => t.memoryId).join(", ");
                const plural = targets.length > 1 ? "memories" : "memory";
                return args.reason?.trim()
                    ? `Archived ${plural} [ID: ${idList}] (${args.reason.trim()}).`
                    : `Archived ${plural} [ID: ${idList}].`;
            }

            return "Error: Unknown action.";
        },
    });
}

function createCtxMemoryListTool(deps: CtxMemoryToolDeps): ToolDefinition {
    const memoryTool = createCtxMemoryTool({
        ...deps,
        allowedActions: [...CTX_MEMORY_DREAMER_ACTIONS],
    });
    return tool({
        description: CTX_MEMORY_LIST_DESCRIPTION,
        args: ctxMemoryListArgsShape,
        async execute(args, toolContext) {
            if (toolContext.agent !== DREAMER_AGENT) {
                return "Error: ctx_memory_list is only available to the dreamer agent.";
            }
            return memoryTool.execute({ ...args, action: "list" }, toolContext);
        },
    });
}

export function createCtxMemoryTools(deps: CtxMemoryToolDeps): Record<string, ToolDefinition> {
    return {
        [CTX_MEMORY_TOOL_NAME]: createCtxMemoryTool(deps),
    };
}

export function createCtxMemoryListTools(deps: CtxMemoryToolDeps): Record<string, ToolDefinition> {
    return {
        [CTX_MEMORY_LIST_TOOL_NAME]: createCtxMemoryListTool(deps),
    };
}

export function createDreamerMemoryTools(deps: CtxMemoryToolDeps): Record<string, ToolDefinition> {
    const memoryTool = createCtxMemoryTool(deps, CTX_MEMORY_CURATE_TOOL_NAME);
    return {
        ...createCtxMemoryListTools(deps),
        [CTX_MEMORY_CURATE_TOOL_NAME]: tool({
            description: "Maintain the project memory pool during Curate.",
            args: ctxMemoryCurateArgsShape,
            async execute(args, toolContext) {
                if (toolContext.agent !== DREAMER_AGENT) {
                    return `Error: ${CTX_MEMORY_CURATE_TOOL_NAME} is only available to the dreamer agent.`;
                }
                return memoryTool.execute(args, toolContext);
            },
        }),
    };
}
