// Pi clone inheritance follows the durable-state rules documented in issue #225.
import { open, stat } from "node:fs/promises";
import type { ContextDatabase } from "@magic-context/core/features/magic-context/storage";
import {
	type CloneCompartmentRow,
	type CloneSessionStateFilter,
	type CloneTagRow,
	type CloneWriterAdmission,
	type CopySessionStateForCloneResult,
	copySessionStateForClone,
	type PendingPiCompactionMarker,
} from "@magic-context/core/features/magic-context/storage";
import { log } from "@magic-context/core/shared/logger";
import { isTransientSqliteError } from "@magic-context/core/shared/sqlite";
import { copyPiDropBranches } from "./drop-branches-pi";
import { convertEntriesToRawMessages } from "./read-session-pi";

const CONTENT_ID_SUFFIX = /:(?:p|file)\d+$/;
const BARE_SESSION_ID =
	/^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;
const loggedCloneStartFailures = new Set<string>();

function logCloneStartFailureOnce(sessionId: string, write: () => void): void {
	if (loggedCloneStartFailures.has(sessionId)) return;
	// Bound retained startup diagnostics in long-lived hosts with many children.
	if (loggedCloneStartFailures.size >= 1024) {
		const oldest = loggedCloneStartFailures.values().next().value;
		if (oldest !== undefined) loggedCloneStartFailures.delete(oldest);
	}
	loggedCloneStartFailures.add(sessionId);
	write();
}

type SessionManagerLike = {
	getSessionId?: () => string | undefined;
	getBranch?: () => unknown[];
	getHeader?: () => { parentSession?: unknown } | null;
};

type CloneContextLike = { sessionManager?: SessionManagerLike };
type CloneStartEventLike = { reason?: unknown; previousSessionFile?: unknown };

// OMP emits session_switch and session_branch after the destination session
// manager exposes the copied transcript through getBranch().
export type PiCloneTransitionRegistrar = (
	event: "session_switch" | "session_branch",
	handler: (event: CloneStartEventLike, ctx: CloneContextLike) => Promise<void>,
) => void;

export interface PiCloneInheritanceDeps {
	/**
	 * Fires as soon as a fork/clone is recognised, with both session ids, before
	 * any state is copied — even when the copy is skipped or fails. A forked
	 * session takes over its parent's place in the project, so anything
	 * session-keyed that should follow it (the workline binding) hooks here.
	 */
	onCloneRecognised?: (sessionId: string, sourceSessionId: string) => void;
	/** Fires after the child's state was copied. */
	onInherited?: (sessionId: string) => void;
	db: ContextDatabase;
	signalPendingMarker: (sessionId: string) => void;
	writeLog?: (message: string) => void;
}

interface ClonePlan {
	sourceSessionId: string;
	destinationSessionId: string;
	isStartup: boolean;
	reason: unknown;
	hadNoMetaAtBusy?: boolean;
}

interface OwedClone extends ClonePlan {
	hadNoMetaAtBusy: boolean;
}

/**
 * What one opening of a session in this process knows about its clone copy:
 * whether the question is settled, and a copy that a busy store postponed.
 * A session that closes and reopens gets a new record; holders of the old one
 * compare identity with the current record before they act.
 */
export interface PiCloneSession {
	readonly sessionId: string;
	settled: boolean;
	owed?: OwedClone;
}

const cloneSessions = new Map<string, PiCloneSession>();

export function beginPiCloneSession(sessionId: string): PiCloneSession {
	let session = cloneSessions.get(sessionId);
	if (!session) {
		session = { sessionId, settled: false };
		cloneSessions.set(sessionId, session);
	}
	return session;
}

export function beginPiCloneSessionForContext(
	ctx: CloneContextLike,
): PiCloneSession | undefined {
	try {
		const id = ctx.sessionManager?.getSessionId?.();
		if (typeof id === "string" && id.length > 0) return beginPiCloneSession(id);
	} catch {
		// No session id is available to track yet.
	}
	return undefined;
}

export function isCurrentPiCloneSession(session: PiCloneSession): boolean {
	return cloneSessions.get(session.sessionId) === session;
}

export function clearPiCloneSession(sessionId: string): void {
	// The host can reopen this id while an old header read or pass is pending.
	// End this opening's record now, without waiting for either: work that
	// still holds the old record can no longer mark or copy for the new one.
	const session = cloneSessions.get(sessionId);
	if (session) {
		session.owed = undefined;
		session.settled = false;
	}
	cloneSessions.delete(sessionId);
}

function markSettled(session: PiCloneSession): void {
	if (!isCurrentPiCloneSession(session)) return;
	session.owed = undefined;
	session.settled = true;
}

function settleNonCloneSession(session: PiCloneSession | undefined): void {
	// A switch is not shutdown: keep a copy already owed by an earlier event.
	if (session && !session.owed) markSettled(session);
}

function entryId(entry: unknown): string | null {
	if (entry === null || typeof entry !== "object") return null;
	const id = (entry as { id?: unknown }).id;
	return typeof id === "string" && id.length > 0 ? id : null;
}

function branchPosition(entries: readonly unknown[], id: string): number {
	return entries.findIndex((entry) => entryId(entry) === id);
}

function latestCompactionFirstKept(entries: readonly unknown[]): string | null {
	for (let index = entries.length - 1; index >= 0; index--) {
		const entry = entries[index];
		if (entry === null || typeof entry !== "object") continue;
		const value = entry as { type?: unknown; firstKeptEntryId?: unknown };
		if (
			value.type === "compaction" &&
			typeof value.firstKeptEntryId === "string" &&
			value.firstKeptEntryId.length > 0
		) {
			return value.firstKeptEntryId;
		}
	}
	return null;
}

function parsePendingMarker(
	raw: string | null,
): PendingPiCompactionMarker | null {
	if (!raw) return null;
	try {
		const value = JSON.parse(raw) as Partial<PendingPiCompactionMarker>;
		if (
			typeof value.firstKeptEntryId === "string" &&
			typeof value.endMessageId === "string" &&
			typeof value.ordinal === "number" &&
			Number.isFinite(value.ordinal) &&
			typeof value.tokensBefore === "number" &&
			Number.isFinite(value.tokensBefore) &&
			typeof value.summary === "string" &&
			typeof value.publishedAt === "number" &&
			Number.isFinite(value.publishedAt)
		) {
			return value as PendingPiCompactionMarker;
		}
	} catch {
		return null;
	}
	return null;
}

function createCloneFilter(
	entries: readonly unknown[],
): CloneSessionStateFilter {
	const rawMessages = convertEntriesToRawMessages([...entries]);
	const rawOrdinalById = new Map(
		rawMessages.map((message) => [message.id, message.ordinal]),
	);
	const validStateIds = new Set<string>(rawOrdinalById.keys());
	const validOrdinals = new Set<number>(rawOrdinalById.values());
	for (const entry of entries) {
		const id = entryId(entry);
		if (id) validStateIds.add(id);
	}
	const includeMessageId = (id: string) => validStateIds.has(id);

	return {
		resolveBoundaryOrdinal: (id) => rawOrdinalById.get(id),
		includeMessageId,
		copySessionNotesAndFacts: true,
		mapOrdinal: (ordinal) => (validOrdinals.has(ordinal) ? ordinal : undefined),
		includeTag: (tag: CloneTagRow) => {
			if (tag.type === "tool") {
				return (
					typeof tag.toolOwnerMessageId === "string" &&
					includeMessageId(tag.toolOwnerMessageId)
				);
			}
			return rawOrdinalById.has(tag.messageId.replace(CONTENT_ID_SUFFIX, ""));
		},
		selectPendingPiMarker: (
			rawState: string | null,
			copiedCompartments: readonly CloneCompartmentRow[],
		): string | null => {
			const pending = parsePendingMarker(rawState);
			if (!pending) return null;
			if (pending.firstKeptEntryId === null) return null;
			const pendingFirstKeptPosition = branchPosition(
				entries,
				pending.firstKeptEntryId,
			);
			if (pendingFirstKeptPosition < 0) return null;

			const mappedOrdinal = rawOrdinalById.get(pending.endMessageId);
			if (mappedOrdinal === undefined) return null;
			const matchingCompartment = copiedCompartments.find(
				(compartment) =>
					compartment.endMessageId === pending.endMessageId &&
					compartment.endMessage === mappedOrdinal,
			);
			if (!matchingCompartment) return null;

			const currentFirstKept = latestCompactionFirstKept(entries);
			if (currentFirstKept !== null) {
				const currentPosition = branchPosition(entries, currentFirstKept);
				if (currentPosition >= pendingFirstKeptPosition) return null;
			}

			return JSON.stringify({ ...pending, ordinal: mappedOrdinal });
		},
	};
}

export async function readPiSessionIdFromFile(
	filePath: string,
): Promise<string> {
	const file = await open(filePath, "r");
	try {
		// Only the header is needed, not a potentially enormous parent transcript.
		// OMP may place a title record before the actual session header.
		const prefix = Buffer.alloc(64 * 1024);
		const { bytesRead } = await file.read(prefix, 0, prefix.length, 0);
		for (const line of prefix
			.subarray(0, bytesRead)
			.toString("utf8")
			.split("\n")) {
			if (!line.trim()) continue;
			let header: { type?: unknown; id?: unknown };
			try {
				header = JSON.parse(line);
			} catch {
				break;
			}
			if (header?.type === "title") continue;
			if (
				header?.type === "session" &&
				typeof header.id === "string" &&
				header.id.length > 0
			)
				return header.id;
			break;
		}
	} finally {
		await file.close();
	}
	throw new Error("previous session file has no valid session header");
}

async function resolveStartupParentSessionId(parent: string): Promise<string> {
	try {
		if ((await stat(parent)).isFile())
			return await readPiSessionIdFromFile(parent);
	} catch (error) {
		const code = (error as { code?: unknown } | null)?.code;
		if (code !== "ENOENT" && code !== "ENOTDIR") throw error;
	}
	// Native Pi stores a file path; OMP forkFrom stores the source UUID. Only
	// accept an explicit ID, never search session directories or guess filenames.
	if (!/[\\/]/.test(parent) && BARE_SESSION_ID.test(parent)) return parent;
	throw new Error(
		"parentSession is neither an existing session file nor a bare session UUID",
	);
}

function isCloneStartup(event: CloneStartEventLike): boolean {
	// Oh My Pi omits reason on startup.
	return event.reason === "startup" || event.reason === undefined;
}

export function beginPiCloneSessionStart(
	event: CloneStartEventLike,
	ctx: CloneContextLike,
): PiCloneSession | undefined {
	const session = beginPiCloneSessionForContext(ctx);
	if (event.reason !== "fork" && !isCloneStartup(event))
		settleNonCloneSession(session);
	return session;
}

/** Attempt the startup copy before any other handler writes destination metadata. */
export async function handlePiCloneSessionStart(
	event: CloneStartEventLike,
	ctx: CloneContextLike,
	deps: PiCloneInheritanceDeps,
	session?: PiCloneSession,
): Promise<CopySessionStateForCloneResult | null> {
	const isStartup = isCloneStartup(event);
	if (event.reason !== "fork" && !isStartup) return null;
	if (session?.settled) return null;
	return inheritPiCloneSession(event, ctx, deps, isStartup, session, true);
}

export function registerPiCloneSessionTransitions(
	on: PiCloneTransitionRegistrar,
	deps: PiCloneInheritanceDeps,
): void {
	on("session_switch", async (event, ctx) => {
		const session = beginPiCloneSessionForContext(ctx);
		if (event.reason !== "fork") return settleNonCloneSession(session);
		await inheritPiCloneSession(event, ctx, deps, false, session);
	});
	on("session_branch", async (event, ctx) => {
		const session = beginPiCloneSessionForContext(ctx);
		// Older Oh My Pi emits the branch without a reason. Its new transcript
		// still has a parent header, which the first turn can read.
		if (event.reason === undefined) return;
		if (
			event.reason !== "fork" &&
			event.reason !== "branch" &&
			event.reason !== "btw"
		)
			return settleNonCloneSession(session);
		await inheritPiCloneSession(event, ctx, deps, false, session);
	});
}

/** Resolve the transcript header's parent ID before taking the writer. A copy that a busy store postponed already knows its parent. */
export function preparePiCloneSession(
	ctx: CloneContextLike,
	deps: PiCloneInheritanceDeps,
	session: PiCloneSession,
	assertCurrent?: () => void,
): ClonePlan | Promise<ClonePlan | null> | null {
	if (!isCurrentPiCloneSession(session) || session.settled) return null;
	if (session.owed) return session.owed;
	const pending = resolveClonePlan(
		{},
		ctx,
		deps,
		true,
		session.sessionId,
		true,
		session,
	);
	if (!pending) {
		markSettled(session);
		return null;
	}
	return pending.then((plan) => {
		assertCurrent?.();
		if (!isCurrentPiCloneSession(session)) return null;
		if (!plan && !session.owed) markSettled(session);
		return plan;
	});
}

export function piCloneIsOwed(session: string | PiCloneSession): boolean {
	if (typeof session === "string")
		return cloneSessions.get(session)?.owed !== undefined;
	return isCurrentPiCloneSession(session) && session.owed !== undefined;
}

export function retryPiCloneBeforeAgentStart(
	ctx: CloneContextLike,
	deps: PiCloneInheritanceDeps,
	session: PiCloneSession,
): Promise<void> | undefined {
	const pending = preparePiCloneSession(ctx, deps, session);
	if (!pending) return;
	return Promise.resolve(pending).then((plan) => {
		if (!plan || !isCurrentPiCloneSession(session) || session.settled) return;
		attemptStandaloneCopy(session.owed ?? plan, ctx, deps, session);
	});
}

/** The writer is held. Publish neither inheritance nor its marker before commit. */
export function writePiCloneInAdmission(
	plan: ClonePlan,
	ctx: CloneContextLike,
	deps: PiCloneInheritanceDeps,
	session: PiCloneSession,
): (() => boolean) | undefined {
	if (session.settled) return;
	const publish: (() => void)[] = [];
	const copy = finishCloneCopy(session.owed ?? plan, ctx, deps, {
		afterCommit: (fn) => publish.push(fn),
	});
	if (copy.kind === "failure" && isTransientSqliteError(copy.error))
		throw copy.error;
	return () => {
		const migrated =
			copy.kind === "complete" && copy.result.kind === "migrated";
		if (!isCurrentPiCloneSession(session)) return migrated;
		markSettled(session);
		for (const effect of publish) effect();
		publishCloneCopy(plan, deps, copy);
		return migrated;
	};
}

async function inheritPiCloneSession(
	event: CloneStartEventLike,
	ctx: CloneContextLike,
	deps: PiCloneInheritanceDeps,
	isStartup: boolean,
	session?: PiCloneSession,
	respectSettled = false,
): Promise<CopySessionStateForCloneResult | null> {
	let destinationSessionId = "unknown";
	try {
		if (session) {
			destinationSessionId = session.sessionId;
		} else {
			const manager = ctx.sessionManager;
			if (typeof manager?.getSessionId !== "function") {
				throw new Error("Pi session manager does not expose getSessionId");
			}
			destinationSessionId = manager.getSessionId() ?? "";
			if (destinationSessionId.length === 0) {
				throw new Error("Pi clone session id is empty");
			}
		}
	} catch (error) {
		logCloneFailure(
			deps,
			"unknown",
			destinationSessionId,
			"resolve-destination",
			error,
		);
		return null;
	}
	const plan =
		session?.owed ??
		(await resolveClonePlan(
			event,
			ctx,
			deps,
			isStartup,
			destinationSessionId,
			false,
			session,
		));
	if (
		session &&
		(!isCurrentPiCloneSession(session) || (respectSettled && session.settled))
	)
		return null;
	if (plan)
		return attemptStandaloneCopy(session?.owed ?? plan, ctx, deps, session);
	if (session && !session.owed) markSettled(session);
	return null;
}

function resolveClonePlan(
	event: CloneStartEventLike,
	ctx: CloneContextLike,
	deps: PiCloneInheritanceDeps,
	isStartup: boolean,
	destinationSessionId: string,
	allowNullParent = false,
	session?: PiCloneSession,
): Promise<ClonePlan | null> | null {
	const writeLog = deps.writeLog ?? log;
	try {
		const sourceReference = isStartup
			? ctx.sessionManager?.getHeader?.()?.parentSession
			: event.previousSessionFile;
		// A header without ancestry is an ordinary new session, not a failed fork.
		if (
			isStartup &&
			(sourceReference === undefined ||
				(allowNullParent && sourceReference === null))
		)
			return null;
		if (typeof sourceReference !== "string" || sourceReference.length === 0) {
			logCloneStartFailureOnce(destinationSessionId, () =>
				writeLog(
					`[magic-context][pi] clone-inheritance: skipped dest=${destinationSessionId} reason=missing-parent`,
				),
			);
			return null;
		}

		const source = isStartup
			? resolveStartupParentSessionId(sourceReference)
			: readPiSessionIdFromFile(sourceReference);
		return source.then(
			(sourceSessionId) => ({
				sourceSessionId,
				destinationSessionId,
				isStartup,
				reason: event.reason,
			}),
			(error: unknown) => {
				if (session && !isCurrentPiCloneSession(session)) return null;
				logCloneFailure(
					deps,
					"unknown",
					destinationSessionId,
					"read-source-header",
					error,
				);
				return null;
			},
		);
	} catch (error) {
		logCloneFailure(
			deps,
			"unknown",
			destinationSessionId,
			"resolve-destination",
			error,
		);
		return null;
	}
}

type CloneCopy =
	| { kind: "complete"; result: CopySessionStateForCloneResult }
	| { kind: "failure"; stage: string; error: unknown };

function finishCloneCopy(
	plan: ClonePlan,
	ctx: CloneContextLike,
	deps: PiCloneInheritanceDeps,
	admission?: CloneWriterAdmission,
): CloneCopy {
	const { sourceSessionId, destinationSessionId, isStartup } = plan;
	let stage = "read-clone-branch";
	try {
		const manager = ctx.sessionManager;
		if (typeof manager?.getBranch !== "function") {
			throw new Error("Pi session manager does not expose getBranch");
		}
		const branchEntries = manager.getBranch();
		if (!Array.isArray(branchEntries)) {
			throw new Error("Pi clone branch is unavailable");
		}

		stage = "copy-state";
		const filter = createCloneFilter(branchEntries);
		const result = copySessionStateForClone(
			deps.db,
			sourceSessionId,
			destinationSessionId,
			{
				...filter,
				// An earlier copy attempt saw no row, so lifecycle writes since then
				// do not make this a resumed clone. All content guards still run.
				requireEmptyDestinationMeta: isStartup && !plan.hadNoMetaAtBusy,
				selectPendingPiMarker: (raw, compartments) => {
					// The copier selects metadata after copying tags, inside its guarded
					// transaction. Carry provenance atomically with those same tag rows.
					copyPiDropBranches(deps.db, sourceSessionId, destinationSessionId);
					return filter.selectPendingPiMarker(raw, compartments);
				},
			},
			admission,
		);
		return { kind: "complete", result };
	} catch (error) {
		return { kind: "failure", stage, error };
	}
}

function attemptStandaloneCopy(
	plan: ClonePlan,
	ctx: CloneContextLike,
	deps: PiCloneInheritanceDeps,
	session: PiCloneSession | undefined,
): CopySessionStateForCloneResult | null {
	const copy = finishCloneCopy(plan, ctx, deps);
	if (
		session &&
		copy.kind === "failure" &&
		copy.stage === "copy-state" &&
		isTransientSqliteError(copy.error) &&
		rememberBusyCopy(plan, deps, session)
	)
		return null;
	if (session) markSettled(session);
	return publishCloneCopy(plan, deps, copy);
}

function rememberBusyCopy(
	plan: ClonePlan,
	deps: PiCloneInheritanceDeps,
	session: PiCloneSession,
): boolean {
	const { destinationSessionId, sourceSessionId } = plan;
	if (!isCurrentPiCloneSession(session) || session.settled || session.owed)
		return true;
	let hadNoMetaAtBusy: boolean;
	try {
		hadNoMetaAtBusy =
			deps.db
				.prepare("SELECT 1 FROM session_meta WHERE session_id = ?")
				.get(destinationSessionId) == null;
	} catch {
		// Without a witness, do not relax the destination guard.
		return false;
	}
	if (hadNoMetaAtBusy || !plan.isStartup) {
		session.owed = { ...plan, hadNoMetaAtBusy };
	} else {
		markSettled(session);
		const writeLog = deps.writeLog ?? log;
		logCloneStartFailureOnce(destinationSessionId, () =>
			writeLog(
				`[magic-context][pi] clone-inheritance: skipped source=${sourceSessionId} dest=${destinationSessionId} because the store was busy and the session already has its own state`,
			),
		);
	}
	return true;
}

/** Admission has rolled back, and the refused-pass bookkeeping has not run yet. */
export function recordPiCloneAdmissionBusy(
	plan: ClonePlan,
	deps: PiCloneInheritanceDeps,
	session: PiCloneSession,
	error: unknown,
): void {
	if (rememberBusyCopy(plan, deps, session)) return;
	markSettled(session);
	publishCloneCopy(plan, deps, { kind: "failure", stage: "copy-state", error });
}

function publishCloneCopy(
	plan: ClonePlan,
	deps: PiCloneInheritanceDeps,
	copy: CloneCopy,
): CopySessionStateForCloneResult | null {
	const { sourceSessionId, destinationSessionId, isStartup, reason } = plan;
	deps.onCloneRecognised?.(destinationSessionId, sourceSessionId);
	if (copy.kind === "failure") {
		logCloneFailure(
			deps,
			sourceSessionId,
			destinationSessionId,
			copy.stage,
			copy.error,
		);
		return null;
	}
	const { result } = copy;
	const writeLog = deps.writeLog ?? log;
	try {
		if (result.kind === "destination-not-empty") {
			writeLog(
				`[magic-context][pi] clone-inheritance: skipped source=${sourceSessionId} dest=${destinationSessionId} stage=destination-guard reason=destination-not-empty`,
			);
			return result;
		}

		if (result.pendingMarkerMigrated) {
			deps.signalPendingMarker(destinationSessionId);
		}
		writeLog(
			`[magic-context][pi] clone-inheritance: migrated compartments=${result.compartmentsCopied} tags=${result.tagsCopied} notes=${result.notesCopied} facts=${result.factsCopied} source=${sourceSessionId} dest=${destinationSessionId} reason=${isStartup ? "startup" : reason}`,
		);
		deps.onInherited?.(destinationSessionId);
		return result;
	} catch (error) {
		logCloneFailure(
			deps,
			sourceSessionId,
			destinationSessionId,
			"signal-marker",
			error,
		);
		return null;
	}
}

function logCloneFailure(
	deps: PiCloneInheritanceDeps,
	sourceSessionId: string,
	destinationSessionId: string,
	stage: string,
	error: unknown,
): void {
	const writeLog = deps.writeLog ?? log;
	logCloneStartFailureOnce(destinationSessionId, () =>
		writeLog(
			`[magic-context][pi] clone-inheritance: failed source=${sourceSessionId} dest=${destinationSessionId} stage=${stage} error=${error instanceof Error ? error.message : String(error)}; run /ctx-wrapup to rebuild, or re-clone`,
		),
	);
}

export const __test = { createCloneFilter, parsePendingMarker };
