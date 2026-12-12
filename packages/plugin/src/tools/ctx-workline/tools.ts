import { type ToolDefinition, tool } from "@opencode-ai/plugin";
import { getMemoriesByIds } from "../../features/magic-context/memory";
import {
    applyWorkline,
    boundSessionIds,
    claimMemories,
    joinWorkline,
    leaveWorkline,
    listWorklines,
    releaseMemories,
    validateWorklineCategories,
    validateWorklineName,
    WORKLINE_CATEGORY_COUNT,
} from "../../features/magic-context/session-worklines";
import type { CtxWorklineArgs, CtxWorklineToolDeps } from "./types";

export type { CtxWorklineArgs, CtxWorklineToolDeps } from "./types";

/**
 * `ctx_workline`: one of several independent lines of work sharing a project,
 * each with its own five category names. A bound session is shown
 * only its lane's memories and the shared ones; the ownership rules live in
 * `features/magic-context/session-worklines.ts`.
 *
 * Actions:
 *   - apply:    create a workline (name + five categories) and bind this session to it
 *   - join:     bind this session to an existing workline
 *   - leave:    unbind this session; it sees every memory in the project again
 *   - list:     show the project's worklines and which one this session is in
 *   - claim:    assign existing memories to this session's workline
 *   - release:  hand claimed memories back to shared
 *
 * Every mutation changes what at least one bound session may see, so on
 * success the host drops the cached m[0]/m[1] of this project's bound sessions
 * through `invalidateSessions`; their next pass re-renders with the new binding.
 * Without that, a session would keep replaying the block rendered before it bound.
 */
export const CTX_WORKLINE_DESCRIPTION = `Worklines: independent lines of work that share this project, each with its own five memory categories.

Use it when this session's work is unrelated to other sessions in the same project (two different tools, a rewrite beside a migration). A session bound to a workline sees only that workline's memories and the shared ones in \`<project-memory>\`; other worklines' memories are withheld.

Actions:
- apply: create a workline and bind this session to it (name, categories: exactly ${WORKLINE_CATEGORY_COUNT} names of your choosing).
- join: bind this session to an existing workline (name).
- leave: unbind this session; it sees every memory in the project again.
- list: show this project's worklines and which one this session is bound to.
- claim: assign existing memories to this session's workline (ids: one or more memory IDs).
- release: hand claimed memories back to shared (ids: one or more memory IDs).
Send action, name, categories and ids on every call; pass an empty list for ids when it does not apply and an empty string for name when it does not apply.`;

export const CTX_WORKLINE_TOOL_NAME = "ctx_workline";

const ctxWorklineArgsShape = {
    action: tool.schema
        .enum(["apply", "join", "leave", "list", "claim", "release"])
        .describe("apply | join | leave | list | claim | release"),
    name: tool.schema
        .string()
        .describe("Workline name for apply and join; pass an empty string otherwise."),
    categories: tool.schema
        .array(tool.schema.string())
        .describe(
            `Exactly ${WORKLINE_CATEGORY_COUNT} category names (UPPER_SNAKE_CASE) for apply; pass an empty list otherwise.`,
        ),
    ids: tool.schema
        .array(tool.schema.number())
        .describe("One or more memory IDs for claim and release; pass an empty list otherwise."),
};

const ctxWorklineArgsSchema = tool.schema.object(ctxWorklineArgsShape).passthrough();

function ok(text: string) {
    return text;
}

function err(text: string) {
    return `Error: ${text}`;
}

/**
 * Run one `ctx_workline` call. `projectPath` is the host's project identity (the memories' project_path)
 * and `sessionId` the session to bind; both come from the host's context.
 */
export async function executeCtxWorkline(
    deps: CtxWorklineToolDeps,
    rawArgs: CtxWorklineArgs,
    context: { projectPath: string; sessionId: string },
): Promise<string> {
    const { projectPath, sessionId } = context;
    const name = typeof rawArgs.name === "string" ? rawArgs.name.trim() : "";
    const ids = Array.isArray(rawArgs.ids)
        ? [...new Set(rawArgs.ids.filter((id) => typeof id === "number"))]
        : [];

    /** A successful store mutation invalidates every bound session of the project. */
    const changed = (message: string): string => {
        if (message.startsWith("Error:") || message.startsWith("This session is not bound"))
            return message;
        deps.invalidateSessions(boundSessionIds(projectPath), projectPath, "workline changed");
        return message;
    };

    switch (rawArgs.action) {
        case "apply": {
            const nameError = validateWorklineName(name);
            if (nameError) return nameError;
            const categories = validateWorklineCategories(rawArgs.categories);
            if (typeof categories === "string") return categories;
            return changed(applyWorkline({ projectPath, sessionId, name, categories }));
        }
        case "join": {
            const nameError = validateWorklineName(name);
            if (nameError) return nameError;
            return changed(joinWorkline({ projectPath, sessionId, name }));
        }
        case "leave":
            return changed(leaveWorkline({ projectPath, sessionId }));
        case "list":
            return listWorklines(projectPath, sessionId);
        case "claim": {
            if (ids.length === 0) return err("'ids' must list at least one memory ID for claim.");
            // Ownership first: an unbound session is refused before any id is
            // looked up, so the message names the real problem.
            const probe = claimMemories({ projectPath, sessionId, ids: [] });
            if (probe.startsWith("Error:")) return probe;
            // Only memories that exist can be owned. Recording a claim for an id
            // that is not in the store would never be visible anywhere and
            // would never be cleaned up; refuse it instead.
            const existing = getMemoriesByIds(deps.db, ids);
            const found = new Map(existing.map((memory) => [memory.id, memory]));
            const missing = ids.filter((id) => !found.has(id));
            if (missing.length > 0) {
                return err(
                    `${missing.join(", ")} ${missing.length === 1 ? "is" : "are"} not in the memory store; nothing was claimed. Use ctx_search to find the memory, or write it first.`,
                );
            }
            // An archived memory cannot be owned either: a claim on it would
            // sit unseen until someone restored the memory, which would then
            // surface as shared. Refuse the whole call, like a missing id.
            const archived = ids.filter((id) => found.get(id)?.status === "archived");
            if (archived.length > 0) {
                return err(
                    `${archived.join(", ")} ${archived.length === 1 ? "is" : "are"} archived; nothing was claimed. Restore ${archived.length === 1 ? "it" : "them"} first.`,
                );
            }
            return changed(claimMemories({ projectPath, sessionId, ids }));
        }
        case "release": {
            if (ids.length === 0) return err("'ids' must list at least one memory ID for release.");
            return changed(releaseMemories({ projectPath, sessionId, ids }));
        }
        default:
            return err(`Unknown action '${String(rawArgs.action)}'.`);
    }
}

/**
 * The OpenCode tool. It reports the lane and its categories but does not yet
 * filter what an OpenCode session is shown: an OpenCode session is always
 * unbound when reading, and sees the whole project.
 */
export function createCtxWorklineTools(deps: CtxWorklineToolDeps): Record<string, ToolDefinition> {
    return {
        [CTX_WORKLINE_TOOL_NAME]: tool({
            description: CTX_WORKLINE_DESCRIPTION,
            args: ctxWorklineArgsShape,
            async execute(rawArgs, context) {
                const parsed = ctxWorklineArgsSchema.safeParse(rawArgs);
                const args = (parsed.success ? parsed.data : rawArgs) as CtxWorklineArgs;
                // The lane is keyed by the project identity the memories are filed
                // under (the same resolver ctx_memory uses), never by the directory.
                const projectPath = context?.directory
                    ? deps.resolveProjectPath?.(context.directory)
                    : undefined;
                if (!projectPath) {
                    return "Error: Could not resolve project identity for workline action.";
                }
                const sessionId = context?.sessionID ?? "";
                return executeCtxWorkline(deps, args, { projectPath, sessionId });
            },
        }),
    };
}
