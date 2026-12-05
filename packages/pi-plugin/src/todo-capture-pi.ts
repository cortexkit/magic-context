import {
	type ContextDatabase,
	updateSessionMeta,
} from "@magic-context/core/features/magic-context/storage";
import { onNoteTrigger } from "@magic-context/core/hooks/magic-context/note-nudger";
import { normalizeTodoStateJson } from "@magic-context/core/hooks/magic-context/todo-view";
import { BoundedSessionMap } from "@magic-context/core/shared/bounded-session-map";
import {
	parseTodos,
	rememberTodowriteToolCallTodos,
	setTodoSnapshot,
	TODO_PRIORITIES,
	TODO_STATUSES,
} from "./tools/todo-view-pi";

export type TodoOverlayUpdater = { update: (sessionId?: string) => void };

type CompatiblePiTodoCapture = {
	normalized: string;
	todos: Exclude<ReturnType<typeof parseTodos>, null>;
};

/**
 * Foreign tools can share the todowrite name. The shared normalizer accepts
 * OpenCode's wider set of strings, so validate the Pi tool's enums first.
 */
function getCompatiblePiTodoCapture(
	todos: unknown,
): CompatiblePiTodoCapture | null {
	if (!Array.isArray(todos)) return null;
	if (!todos.every(hasPiTodowriteEnumValues)) return null;
	const normalized = normalizeTodoStateJson(todos);
	if (normalized === null) return null;
	const parsed = parseTodos(todos);
	if (parsed === null) return null;
	return { normalized, todos: parsed };
}

function hasPiTodowriteEnumValues(todo: unknown): boolean {
	if (todo === null || typeof todo !== "object") return false;
	const { status, priority } = todo as { status?: unknown; priority?: unknown };
	return (
		(TODO_STATUSES as readonly unknown[]).includes(status) &&
		(priority === undefined ||
			(TODO_PRIORITIES as readonly unknown[]).includes(priority))
	);
}

type TodoCaptureTarget = {
	db: ContextDatabase;
	sessionId: string;
	todowriteEnabled: boolean;
	todoOverlay?: TodoOverlayUpdater;
	persist: boolean;
};

function applyCompatiblePiTodoCapture(
	args: TodoCaptureTarget & {
		toolCallId?: string;
		capture: CompatiblePiTodoCapture;
	},
): void {
	rememberTodowriteToolCallTodos(args.toolCallId, args.capture.todos);
	if (args.todowriteEnabled) {
		setTodoSnapshot(args.sessionId, args.capture.todos);
		args.todoOverlay?.update(args.sessionId);
	}
	if (args.persist) {
		updateSessionMeta(args.db, args.sessionId, {
			lastTodoState: args.capture.normalized,
		});
	}
}

/** Capture one compatible todo payload without changing the host's messages. */
export function capturePiTodowriteArgsIfCompatible(
	args: TodoCaptureTarget & {
		todos: unknown;
		toolCallId?: string;
	},
): boolean {
	const capture = getCompatiblePiTodoCapture(args.todos);
	if (capture === null) return false;
	applyCompatiblePiTodoCapture({ ...args, capture });
	return true;
}

/** Capture the first compatible todowrite block in an assistant message. */
export function capturePiTodowriteMessageIfCompatible(
	args: TodoCaptureTarget & {
		message: unknown;
	},
): boolean {
	const msg = args.message as { role?: unknown; content?: unknown } | undefined;
	if (msg?.role !== "assistant" || !Array.isArray(msg.content)) {
		return false;
	}

	for (const block of msg.content) {
		if (!block || typeof block !== "object") continue;
		const b = block as {
			type?: unknown;
			name?: unknown;
			arguments?: unknown;
		};
		if (b.type !== "toolCall") continue;
		if (typeof b.name !== "string") continue;
		if (b.name !== "todowrite") continue;
		const capture = getCompatiblePiTodoCapture(
			(b.arguments as { todos?: unknown } | null | undefined)?.todos,
		);
		if (capture === null) continue;
		applyCompatiblePiTodoCapture({ ...args, capture });
		return true;
	}

	return false;
}

/** A direct call can reach both the host event and the built-in tool. */
export function createPiTodosCompleteTrigger(db: ContextDatabase) {
	const recent = new BoundedSessionMap<true>(256);
	return (sessionId: string, toolCallId?: string): void => {
		const key = toolCallId
			? JSON.stringify([sessionId, toolCallId])
			: undefined;
		if (key && recent.get(key)) return;
		onNoteTrigger(db, sessionId, "todos_complete");
		if (key) recent.set(key, true);
	};
}
