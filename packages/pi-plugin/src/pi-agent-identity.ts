// Oh My Pi tells an extension which agent a session runs: `ctx.agent.kind` is
// "main" for a top-level session and "sub" for any session another agent
// spawned (task children, eval agents, and forks of a session). A spawned session runs in
// the parent's process with its own extension instance and session id, so
// without this record Magic Context would treat it as a primary session and
// give it a history head with the project's docs and memories, a summarizer
// and the primary-only nudges. Pi has no such field and no built-in child
// sessions; its sessions are left as they are.

import {
	type ContextDatabase,
	getOrCreateSessionMeta,
	updateSessionMeta,
} from "@magic-context/core/features/magic-context/storage";
import { BoundedSessionMap } from "@magic-context/core/shared/bounded-session-map";
import { sessionLog } from "@magic-context/core/shared/logger";
import { isTransientSqliteError } from "@magic-context/core/shared/sqlite";
import { rememberSubagentParent } from "./subagent-scope";

/** Sessions whose first observation did not require a write or is already durable. */
const checkedSessions = new BoundedSessionMap<true>(1000);
const spawnedIdentity = { isSubagent: true } as const;
type SpawnedIdentity = typeof spawnedIdentity;
// Each entry represents a session in this process whose write met a busy store
// and whose runtime has not shut down. Switching away does not close an Oh My Pi
// session. Do not evict an unwritten child: it could then run as primary.
const pendingIdentities = new Map<string, SpawnedIdentity>();
type SpawnDecision = "already-recorded" | "keep-primary" | "recorded";

function readAgentKind(ctx: unknown): unknown {
	try {
		return (ctx as { agent?: { kind?: unknown } } | null)?.agent?.kind;
	} catch {
		return undefined;
	}
}

/**
 * Record an Oh My Pi spawned session as a subagent, from the first event this
 * process sees for it (session_start, or before_agent_start when the extension
 * was loaded after the session started). Retry a busy write with the original
 * identity, not with the current event's kind: Oh My Pi also reports an
 * advisor's tool calls to the advising session's handlers with kind "sub",
 * and those must not reclassify the advising session.
 *
 * Oh My Pi also runs forks of a session as "sub": a `/tan` clone of the
 * current session, and a task child forked from an earlier session (Oh My
 * Pi's "seance" agent). When the
 * clone inheritance (which runs before this record) copied the source
 * session's compartments into the new session, the session
 * continues that one and stays primary, keeping the history head that renders
 * those compartments, as a fork does on OpenCode. The compartments are what
 * decides it, not the session header's parent: an ordinary task child names
 * its parent there too, and inherits no compartments.
 */
export function recordPiSpawnedSession(
	db: ContextDatabase,
	sessionId: string,
	ctx: unknown,
	deferUntilAdmission = false,
): void {
	if (checkedSessions.has(sessionId)) return;
	// pi records a pi-subagents child in a `pi-subagents:parent` custom entry.
	// Remembering it here (before anything else looks at the session) is what
	// makes the child share its parent's memory board and lose the board tools.
	rememberSubagentParent(sessionId, ctx);
	const identity =
		pendingIdentities.get(sessionId) ??
		(readAgentKind(ctx) === "sub" ? spawnedIdentity : undefined);
	if (!identity) {
		checkedSessions.set(sessionId, true);
		return;
	}
	// A copy of the parent's state that a busy store postponed may still give
	// this child history. Save its original kind
	// without classifying an empty destination that has not inherited yet.
	if (deferUntilAdmission) {
		pendingIdentities.set(sessionId, identity);
		return;
	}
	let decision: SpawnDecision;
	try {
		decision = persistSpawnedIdentity(db, sessionId, identity);
	} catch (error) {
		if (!isTransientSqliteError(error)) throw error;
		pendingIdentities.set(sessionId, identity);
		sessionLog(
			sessionId,
			"Oh My Pi spawned session: identity write deferred (storage busy)",
		);
		return;
	}
	finishSpawnedIdentity(sessionId, decision);
}

/**
 * Store a remembered identity from inside the caller's open write
 * transaction. The returned function forgets the remembered identity; call it
 * only after that transaction has committed, so a rollback keeps it for the
 * next attempt.
 */
export function writePendingPiSpawnedSession(
	db: ContextDatabase,
	sessionId: string,
): (() => void) | undefined {
	const identity = pendingIdentities.get(sessionId);
	if (!identity) return;
	const decision = persistSpawnedIdentity(db, sessionId, identity);
	return () => finishSpawnedIdentity(sessionId, decision);
}

function persistSpawnedIdentity(
	db: ContextDatabase,
	sessionId: string,
	identity: SpawnedIdentity,
): SpawnDecision {
	if (getOrCreateSessionMeta(db, sessionId).isSubagent)
		return "already-recorded";
	if (hasCompartments(db, sessionId)) return "keep-primary";
	updateSessionMeta(db, sessionId, identity);
	return "recorded";
}

function finishSpawnedIdentity(
	sessionId: string,
	decision: SpawnDecision,
): void {
	pendingIdentities.delete(sessionId);
	checkedSessions.set(sessionId, true);
	if (decision === "keep-primary") {
		sessionLog(
			sessionId,
			"Oh My Pi spawned session (agent kind sub) has compartments from its source session: kept primary",
		);
	} else if (decision === "recorded") {
		sessionLog(
			sessionId,
			"Oh My Pi spawned session (agent kind sub): recorded as a subagent",
		);
	}
}

function hasCompartments(db: ContextDatabase, sessionId: string): boolean {
	return (
		db
			.prepare(
				"SELECT 1 AS present FROM compartments WHERE session_id = ? LIMIT 1",
			)
			.get(sessionId) != null
	);
}

export function clearPiSpawnedSessionCheck(sessionId: string): void {
	pendingIdentities.delete(sessionId);
	checkedSessions.delete(sessionId);
}
