/**
 * Pi-side `ctx_workline` tool.
 *
 * Lets a session claim one of several independent lines of work that share a
 * project directory, each with its own five category names. A bound session is
 * shown only its own lane's memories and the shared ones; see
 * `features/magic-context/session-worklines.ts` for the ownership rules.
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
 * success the registration is asked to drop the cached m[0]/m[1] of this
 * project's bound sessions; their next pass re-renders with the new binding.
 * Without that, a session would keep replaying the block rendered before it bound.
 */

import type { ToolDefinition } from "@earendil-works/pi-coding-agent";
import { getMemoriesByIds } from "@magic-context/core/features/magic-context/memory";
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
} from "@magic-context/core/features/magic-context/session-worklines";
import type { ContextDatabase } from "@magic-context/core/features/magic-context/storage";
import { type Static, Type } from "typebox";

export const CTX_WORKLINE_DESCRIPTION = `Worklines: independent lines of work that share this project directory, each with its own five memory categories.

Use it when this session's work is unrelated to other sessions on the same directory (two different tools, a rewrite beside a migration). A session bound to a workline sees only that workline's memories and the shared ones in \`<project-memory>\`; other worklines' memories are withheld.

Actions:
- apply: create a workline and bind this session to it (name, categories: exactly ${WORKLINE_CATEGORY_COUNT} names of your choosing).
- join: bind this session to an existing workline (name).
- leave: unbind this session; it sees every memory in the project again.
- list: show this project's worklines and which one this session is bound to.
- claim: assign existing memories to this session's workline (ids: one or more memory IDs).
- release: hand claimed memories back to shared (ids: one or more memory IDs).
Send action, name, categories and ids on every call; pass an empty list for ids when it does not apply and an empty string for name when it does not apply.`;

const ParamsShape = {
	action: Type.Union(
		["apply", "join", "leave", "list", "claim", "release"].map((a) =>
			Type.Literal(a),
		),
		{ description: "apply | join | leave | list | claim | release" },
	),
	name: Type.String({
		description:
			"Workline name for apply and join; pass an empty string otherwise.",
	}),
	categories: Type.Array(Type.String(), {
		description: `Exactly ${WORKLINE_CATEGORY_COUNT} category names for apply; pass an empty list otherwise.`,
	}),
	ids: Type.Array(Type.Number(), {
		description:
			"One or more memory IDs for claim and release; pass an empty list otherwise.",
	}),
};
const ParamsSchema = Type.Object(ParamsShape, { additionalProperties: true });
type CtxWorklineParams = Static<typeof ParamsSchema>;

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

/** Reject invalid raw arguments before host coercion. */
function rejectInvalidArguments(args: unknown): void {
	if (args === null || typeof args !== "object") return;
	const record = args as Record<string, unknown>;
	if (record.name !== undefined && typeof record.name !== "string") {
		throw new Error("Error: 'name' must be a string.");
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
	if (
		record.categories !== undefined &&
		(!Array.isArray(record.categories) ||
			record.categories.some((c) => typeof c !== "string"))
	) {
		throw new Error("Error: 'categories' must be an array of strings.");
	}
}

export interface CtxWorklineToolDeps {
	db: ContextDatabase;
	/**
	 * Drop the cached m[0]/m[1] of the given sessions so their next pass
	 * re-renders. Injected by the registration to keep the tool layer free of
	 * the context handler (which imports this file).
	 */
	invalidateSessions: (sessionIds: string[], reason: string) => void;
}

export function createCtxWorklineTool(
	deps: CtxWorklineToolDeps,
): ToolDefinition<typeof ParamsSchema> {
	/** A successful store mutation invalidates every bound session of the project. */
	const changed = (directory: string, message: string): string => {
		if (
			message.startsWith("Error:") ||
			message.startsWith("This session is not bound")
		)
			return message;
		deps.invalidateSessions(boundSessionIds(directory), "workline changed");
		return message;
	};

	return {
		name: "ctx_workline",
		label: "Magic Context: Workline",
		description: CTX_WORKLINE_DESCRIPTION,
		parameters: ParamsSchema,
		prepareArguments(args) {
			rejectInvalidArguments(args);
			return args as CtxWorklineParams;
		},
		async execute(_toolCallId, params, _signal, _onUpdate, ctx) {
			const directory = ctx.cwd;
			const sessionId = ctx.sessionManager.getSessionId();
			const name = typeof params.name === "string" ? params.name.trim() : "";
			const ids = Array.isArray(params.ids) ? [...new Set(params.ids)] : [];

			switch (params.action) {
				case "apply": {
					const nameError = validateWorklineName(name);
					if (nameError) return err(nameError);
					const categories = validateWorklineCategories(params.categories);
					if (typeof categories === "string") return err(categories);
					return ok(
						changed(
							directory,
							applyWorkline({ directory, sessionId, name, categories }),
						),
					);
				}
				case "join": {
					const nameError = validateWorklineName(name);
					if (nameError) return err(nameError);
					return ok(
						changed(directory, joinWorkline({ directory, sessionId, name })),
					);
				}
				case "leave":
					return ok(
						changed(directory, leaveWorkline({ directory, sessionId })),
					);
				case "list":
					return ok(listWorklines(directory, sessionId));
				case "claim": {
					if (ids.length === 0) {
						return err(
							"Error: 'ids' must list at least one memory ID for claim.",
						);
					}
					const existing = new Set(
						getMemoriesByIds(deps.db, ids).map((memory) => memory.id),
					);
					const missing = ids.filter((id) => !existing.has(id));
					const message = claimMemories({ directory, sessionId, ids });
					const full =
						missing.length > 0
							? `${message}\nNote: ${missing.join(", ")} ${missing.length === 1 ? "is" : "are"} not in the memory store; ${missing.length === 1 ? "its" : "their"} claim is recorded anyway.`
							: message;
					return ok(changed(directory, full));
				}
				case "release": {
					if (ids.length === 0) {
						return err(
							"Error: 'ids' must list at least one memory ID for release.",
						);
					}
					return ok(changed(directory, releaseMemories({ directory, ids })));
				}
				default:
					return err(`Error: Unknown action '${String(params.action)}'.`);
			}
		},
	};
}
