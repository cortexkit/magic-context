// A pi-subagents child session runs in the parent's process with its own
// session id and its own extension instance, and pi records the parent in a
// `pi-subagents:parent` custom entry (written by pi-subagents when it creates
// the child session). Two rules follow from that:
//
//   1. A subagent gets no memory-board tools. Its tool list comes from the
//      agent definition, so a custom agent with `tools: "*"` would otherwise
//      hand it ctx_memory/ctx_search/ctx_workline/ctx_note. The refusal is per
//      call, which holds regardless of the allowlist.
//   2. A subagent sees the board its parent sees: the workline binding is the
//      parent's. Without this a subagent reads every lane of the project, i.e.
//      more than the agent that spawned it.
//
// Subagent-ness is never inferred from the session header's parentSession:
// fork and clone sessions have one too and they are primary sessions.

import { BoundedSessionMap } from "@magic-context/core/shared/bounded-session-map";

const MARKER_TYPE = "pi-subagents:parent";

/** child session id -> parent session id, for sessions pi-subagents spawned. */
const parents = new BoundedSessionMap<string>(2000);

function readMarker(ctx: unknown): string | undefined {
	try {
		const manager = (
			ctx as { sessionManager?: { getEntries?: () => unknown[] } } | null
		)?.sessionManager;
		const entries = manager?.getEntries?.();
		if (!Array.isArray(entries)) return undefined;
		for (let index = entries.length - 1; index >= 0; index -= 1) {
			const entry = entries[index] as
				| {
						type?: unknown;
						customType?: unknown;
						data?: { parentSessionId?: unknown };
				  }
				| undefined;
			if (entry?.type !== "custom" || entry.customType !== MARKER_TYPE)
				continue;
			const parent = entry.data?.parentSessionId;
			if (typeof parent === "string" && parent.trim()) return parent.trim();
		}
	} catch {
		// A session whose entries cannot be read is treated as primary: refusing
		// to classify must never deny a primary session its own tools.
	}
	return undefined;
}

/**
 * Remember that a session is a pi-subagents child. Returns the parent session
 * id, or undefined when this session is not a child. Idempotent.
 */
export function rememberSubagentParent(
	sessionId: string,
	ctx: unknown,
): string | undefined {
	const known = parents.get(sessionId);
	if (known) return known;
	const parent = readMarker(ctx);
	if (parent) parents.set(sessionId, parent);
	return parent;
}

export function subagentParentOf(sessionId: string): string | undefined {
	return parents.get(sessionId);
}

/**
 * The session whose memory-board view this session shares: the parent for a
 * subagent, itself otherwise.
 */
export function memoryScopeSessionId(sessionId: string): string {
	return parents.get(sessionId) ?? sessionId;
}

export function forgetSubagentParent(sessionId: string): void {
	parents.delete(sessionId);
}

/**
 * A subagent gets none of the memory-board tools, whatever its agent
 * definition's tool list says. Returns the refusal text, or undefined when the
 * caller may proceed.
 */
export function subagentToolRefusal(
	sessionId: string,
	ctx: unknown,
	toolName: string,
): string | undefined {
	if (!rememberSubagentParent(sessionId, ctx)) return undefined;
	return `Error: ${toolName} is not available in a subagent session. The agent that spawned this session owns the memory board; report what you learned back to it instead.`;
}
