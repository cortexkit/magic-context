/**
 * Pi-side `todowrite` tool.
 *
 * # Why this exists
 *
 * OpenCode ships a built-in `todowrite` tool that the agent uses to manage
 * work-tracking state. Magic Context captures that state in
 * `session_meta.last_todo_state` via the `tool.execute.after` hook so the
 * synthetic-todowrite injector can resurface it across cache-busts.
 *
 * Pi-coding-agent has NO built-in `todowrite` — Pi treats todo management
 * as an extension concern (see `pi-mono/packages/coding-agent/examples/extensions/todo.ts`
 * for a community example). That means:
 *   1. The Pi LLM won't see a `todowrite` tool unless something registers it.
 *   2. Without registration, the agent can't emit `todowrite` calls, so
 *      synthetic-todowrite injection has nothing to surface.
 *   3. e2e tests can't drive the capture path either.
 *
 * Magic Context provides a built-in `todowrite` to close this parity gap.
 * The tool is intentionally minimal: it accepts the same `{ todos: [...] }`
 * shape OpenCode uses, returns a pretty-printed JSON acknowledgement and
 * snapshots the list for replay when Magic Context next rebuilds the request.
 *
 * Wire-shape parity verified against:
 *   - OpenCode source: `~/Work/OSS/opencode/packages/opencode/src/tool/todo.ts`
 *   - Synthetic part shape: `packages/plugin/src/hooks/magic-context/todo-view.ts`
 */

import type { ToolDefinition } from "@earendil-works/pi-coding-agent";
import {
	type ContextDatabase,
	getOrCreateSessionMeta,
} from "@magic-context/core/features/magic-context/storage";
import {
	TITLE_DONE_STATUSES,
	TODO_PRIORITIES,
	TODO_STATUSES,
} from "@magic-context/core/hooks/magic-context/todo-view";
import { log } from "@magic-context/core/shared/logger";
import { type Static, Type } from "typebox";
import { resolveSessionId } from "../commands/pi-command-utils";
import { canRenderPiRows, hasOmpRowsTui } from "../pi-tui-compat";
import {
	capturePiTodowriteArgsIfCompatible,
	type TodoOverlayUpdater,
} from "../todo-capture-pi";
import {
	renderTodowriteCall,
	renderTodowriteResult,
	TODO_TOOL_NAME,
} from "./todo-view-pi";

const TodoItem = Type.Object({
	content: Type.String({ description: "Brief description of the task" }),
	status: Type.Union(TODO_STATUSES.map((v) => Type.Literal(v))),
	priority: Type.Optional(
		Type.Union(TODO_PRIORITIES.map((v) => Type.Literal(v))),
	),
	id: Type.Optional(
		Type.String({ description: "Optional stable id for the todo" }),
	),
});

const TodowriteParams = Type.Object({
	todos: Type.Array(TodoItem, {
		description:
			"Replace the current task list with this complete set of todos. Include every task you intend to track this turn — pending, in_progress, completed, or cancelled — because the list overwrites previous state.",
	}),
});

type TodowriteParamsT = Static<typeof TodowriteParams>;

const PROMPT_SNIPPET = "Manage a task list to track multi-step progress";

const PROMPT_GUIDELINES = [
	"Use `todowrite` for non-trivial work spanning 3+ steps, when the user gives you multiple tasks, or when you need to track progress across a verify/fix loop. Skip it for single-shot answers or trivial one-step work.",
	"Pass the COMPLETE updated todo list every time. This tool replaces the prior list rather than appending to it, so include pending, in_progress, completed, and cancelled tasks that should remain visible.",
	"When starting a task, mark exactly one todo `in_progress` before doing the work. Mark items `completed` immediately when done; use `cancelled` only for work that is no longer needed.",
	"Never mark a todo completed if verification is failing, implementation is partial, or an unresolved blocker remains. Keep it `in_progress` and add or update a todo for the blocker instead.",
];

type TodowriteCapture = {
	db: ContextDatabase;
	todowriteEnabled: boolean;
	compactionOff: boolean;
	todoOverlay?: TodoOverlayUpdater;
	onTodosComplete?: (sessionId: string, toolCallId: string) => void;
};

export function createTodowriteTool(
	capture?: TodowriteCapture,
): ToolDefinition<typeof TodowriteParams> {
	return {
		name: TODO_TOOL_NAME,
		label: "Todos",
		description: "Manage the session task list.",
		promptSnippet: PROMPT_SNIPPET,
		promptGuidelines: PROMPT_GUIDELINES,
		parameters: TodowriteParams,
		async execute(
			toolCallId,
			params: TodowriteParamsT,
			_signal,
			_onUpdate,
			ctx,
		) {
			const todos = params.todos ?? [];
			// A shell-mounted call may not have its own tool_execution_start.
			// The execute context identifies the session regardless of dispatch.
			if (capture?.todowriteEnabled && ctx?.sessionManager) {
				try {
					const sessionId = resolveSessionId(ctx);
					if (sessionId) {
						const {
							db,
							todowriteEnabled,
							todoOverlay,
							compactionOff,
							onTodosComplete,
						} = capture;
						const { isSubagent } = getOrCreateSessionMeta(db, sessionId);
						const compatible = capturePiTodowriteArgsIfCompatible({
							db,
							sessionId,
							todos,
							todowriteEnabled,
							todoOverlay,
							persist: !isSubagent,
							toolCallId,
						});
						if (
							compatible &&
							!compactionOff &&
							!isSubagent &&
							todos.length > 0 &&
							todos.every(
								({ status }) =>
									status === "completed" || status === "cancelled",
							)
						) {
							onTodosComplete?.(sessionId, toolCallId);
						}
					}
				} catch (err) {
					// Like event capture, a failed snapshot must not change the tool result.
					log(`todowrite capture failed (continuing): ${String(err)}`);
				}
			}
			const active = todos.filter(
				(todo) => !TITLE_DONE_STATUSES.has(todo.status),
			).length;
			return {
				content: [
					{
						type: "text",
						text: JSON.stringify(todos, null, 2),
					},
				],
				details: {
					todos,
					title: `${active} todos`,
					truncated: false,
				},
			};
		},
		...(canRenderPiRows && {
			// OMP passes theme methods on its render options, but does not pass
			// Pi's tool-call context. The args and result details hold the list.
			renderCall: (args, theme, context) =>
				renderTodowriteCall(args, theme, hasOmpRowsTui ? undefined : context),
			renderResult: (result, _opts, theme, context) =>
				renderTodowriteResult(
					result,
					theme,
					hasOmpRowsTui ? undefined : context,
				),
		}),
	};
}
