// A pi-subagents child session runs in the parent's process with its own
// session id and its own extension instance, and pi-subagents records the
// parent in a `pi-subagents:parent` custom entry of the child's own branch.
// Two rules follow from that:
//
//   1. A subagent gets no memory-board tools. Its tool list comes from the
//      agent definition, so a custom agent with `tools: "*"` would otherwise
//      hand it ctx_memory/ctx_search/ctx_workline/ctx_note. The refusal is per
//      call, which holds regardless of the allowlist.
//   2. A subagent sees the board of the agent that started the chain: the
//      workline binding is the top-level ancestor's. Without this a subagent
//      reads every lane of the project, i.e. more than the agent that spawned
//      it, and so does a subagent of a subagent.
//
// Subagent-ness is never inferred from the session header's parentSession:
// fork and clone sessions have one too and they are primary sessions.
//
// The map below is a fast path, not the authority. `rememberSubagentParent`
// runs again on every context pass, so an evicted entry is re-derived from the
// session's own markers — a bounded cache must never decide who may see a lane.

import { BoundedSessionMap } from "@magic-context/core/shared/bounded-session-map";

const MARKER_TYPE = "pi-subagents:parent";
/** A chain deeper than this is a bug; stop and treat the chain as unrooted. */
const MAX_CHAIN = 32;

/** session id -> the top-level (primary) session id of the chain it belongs to. */
const roots = new BoundedSessionMap<string>(4000);
/** session id -> its direct pi-subagents parent, as recorded by pi-subagents. */
const directParents = new BoundedSessionMap<string>(4000);

type Entry = {
	type?: unknown;
	customType?: unknown;
	data?: { parentSessionId?: unknown };
};

function markerParent(entries: unknown): string | undefined {
	if (!Array.isArray(entries)) return undefined;
	for (const raw of entries) {
		const entry = raw as Entry | undefined;
		// pi-subagents writes the marker before the child's first message. A
		// conversation that already started is a session that merely inherited
		// the entry (a fork of a child), not a child itself.
		if (entry?.type === "message") return undefined;
		if (entry?.type !== "custom" || entry.customType !== MARKER_TYPE) continue;
		const parent = entry.data?.parentSessionId;
		if (typeof parent === "string" && parent.trim()) return parent.trim();
	}
	return undefined;
}

/**
 * Read the marker from the session's ACTIVE branch only. A `custom` entry left
 * on an abandoned branch (a fork inherits the file, then moves on) must not
 * turn a primary session into a permanent subagent.
 */
function readMarker(ctx: unknown): string | undefined {
	try {
		const manager = (
			ctx as {
				sessionManager?: {
					getBranch?: () => unknown;
					getEntries?: () => unknown;
				};
			} | null
		)?.sessionManager;
		const branch = manager?.getBranch?.();
		if (Array.isArray(branch)) {
			const parent = markerParent(branch);
			if (parent) return parent;
			// An empty branch while the session has entries is not a branch view at
			// all (a host that only fills getEntries); fall back rather than treat a
			// child as primary.
			if (branch.length > 0) return undefined;
		}
		return markerParent(manager?.getEntries?.());
	} catch {
		// A session whose entries cannot be read is treated as primary: refusing
		// to classify must never deny a primary session its own tools.
	}
	return undefined;
}

/**
 * Remember that a session belongs to a pi-subagents chain. Returns the
 * top-level ancestor's session id, or undefined when the session is primary.
 * Idempotent; safe to call on every pass.
 */
export function rememberSubagentParent(
	sessionId: string,
	ctx: unknown,
): string | undefined {
	const known = roots.get(sessionId);
	if (known) return known;
	const parent = readMarker(ctx);
	if (!parent || parent === sessionId) return undefined;
	directParents.set(sessionId, parent);
	// Walk up so a grandchild resolves the same board as its grandparent. The
	// entry for an intermediate child is normally already here, because every
	// child session registers its own marker before it spawns anything.
	let root = parent;
	for (let hop = 0; hop < MAX_CHAIN; hop += 1) {
		const up = directParents.get(root) ?? roots.get(root);
		if (!up || up === root) break;
		root = up;
	}
	roots.set(sessionId, root);
	return root;
}

export function subagentParentOf(sessionId: string): string | undefined {
	return directParents.get(sessionId);
}

/**
 * The session whose memory-board view this session shares: the top-level
 * ancestor for a subagent, itself otherwise.
 */
export function memoryScopeSessionId(sessionId: string): string {
	return roots.get(sessionId) ?? sessionId;
}

/** True when this session is a pi-subagents child (not a fork, not primary). */
export function isScopedSubagent(ctx: unknown, sessionId: string): boolean {
	return rememberSubagentParent(sessionId, ctx) !== undefined;
}

export function forgetSubagentParent(sessionId: string): void {
	roots.delete(sessionId);
	directParents.delete(sessionId);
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
