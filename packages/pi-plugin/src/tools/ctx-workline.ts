/**
 * Pi-side `ctx_workline` tool: a typebox schema over the host-agnostic
 * `executeCtxWorkline`, which owns the actions and messages.
 */

import type { ToolDefinition } from "@earendil-works/pi-coding-agent";
import {
	CTX_WORKLINE_DESCRIPTION,
	type CtxWorklineArgs,
	type CtxWorklineToolDeps,
	executeCtxWorkline,
} from "@magic-context/core/tools/ctx-workline/tools";
import { type Static, Type } from "typebox";
import { subagentToolRefusal } from "../subagent-scope";

const ParamsSchema = Type.Object(
	{
		action: Type.Union(
			["apply", "join", "leave", "list", "claim", "release"].map((action) =>
				Type.Literal(action),
			),
			{ description: "apply | join | leave | list | claim | release" },
		),
		name: Type.String({
			description:
				"Workline name for apply and join; pass an empty string otherwise.",
		}),
		categories: Type.Array(Type.String(), {
			description:
				"Exactly 5 category names (UPPER_SNAKE_CASE) for apply; pass an empty list otherwise.",
		}),
		ids: Type.Array(Type.Number(), {
			description:
				"One or more memory IDs for claim and release; pass an empty list otherwise.",
		}),
	},
	{ additionalProperties: true },
);
type CtxWorklineParams = Static<typeof ParamsSchema>;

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
			record.categories.some((category) => typeof category !== "string"))
	) {
		throw new Error("Error: 'categories' must be an array of strings.");
	}
}

export function createCtxWorklineTool(
	deps: CtxWorklineToolDeps,
): ToolDefinition<typeof ParamsSchema> {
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
			const worklineSessionId = ctx.sessionManager.getSessionId();
			const subagentRefusal = deps.denySubagentSessions
				? subagentToolRefusal(worklineSessionId, ctx, "ctx_workline")
				: undefined;
			if (subagentRefusal)
				return {
					content: [{ type: "text" as const, text: subagentRefusal }],
					details: undefined,
					isError: true,
				};
			// The same resolver ctx_memory files memories under, so the lane is keyed
			// by the identity the rows have — never by the working directory.
			const projectPath = deps.resolveProjectPath?.(ctx.cwd);
			if (!projectPath) {
				return {
					content: [
						{
							type: "text" as const,
							text: "Error: Could not resolve project identity for workline action.",
						},
					],
					details: undefined,
					isError: true,
				};
			}
			const text = await executeCtxWorkline(deps, params as CtxWorklineArgs, {
				projectPath,
				sessionId: worklineSessionId,
			});
			return {
				content: [{ type: "text" as const, text }],
				details: undefined,
				...(text.startsWith("Error:") ? { isError: true } : {}),
			};
		},
	};
}
