import type { ContextDatabase } from "@magic-context/core/features/magic-context/storage";
import {
	addNativeReasoningIds,
	PersistedReplayStateError,
	saveNativeToolInputs,
	withNativeReplayWriteBarrier,
} from "@magic-context/core/features/magic-context/storage-native-replay";
import { ReplayDocumentError } from "@magic-context/core/features/magic-context/storage-replay-document";
import { sessionLog } from "@magic-context/core/shared/logger";
import { isRecord } from "@magic-context/core/shared/record-type-guard";
import {
	clearNativeReasoning,
	NATIVE_TOOL_REMOVAL_MARKER,
	REPLACED_TOOL_INPUT_KEY,
	rewriteNativeToolInput,
} from "./native-replay-pi";
import { SYNTH_USER_ID_PREFIX } from "./read-session-pi";

const isReplacedToolInput = (input: unknown): boolean =>
	isRecord(input) && REPLACED_TOOL_INPUT_KEY in input;

type ReplayArgs = {
	db: ContextDatabase;
	sessionId: string;
	messages: unknown[];
};

type RemovalBatch = {
	saved: Map<string, string> | undefined;
	planned: Map<string, string>;
	requested: Map<string, string>;
	pending: Map<string, string>;
	flushed: boolean;
	flush: () => void;
	persistPending: () => void;
};
const removalBatches = new WeakMap<
	ContextDatabase,
	Map<string, RemovalBatch>
>();

export class PiToolRemovalBatchError extends Error {
	constructor(cause: unknown) {
		super("Native tool removal batch could not be persisted", { cause });
	}
}

/**
 * Authorize against a private, ordered overlay, then merge the native tool inputs
 * once alongside selected tool tags' status updates and pending-operation
 * deletions, unless another native writer needs the earlier keys published first.
 * The caller owns the transaction and must flush before recording which
 * provider-signed reasoning blocks were omitted. Publish the permission map only
 * after that caller returns successfully; outer transactions register restoration
 * on rollback.
 */
export function withPiToolRemovalBatch<T>(
	args: {
		db: ContextDatabase;
		sessionId: string;
		saved: Map<string, string> | undefined;
		rollbackObservations?: (() => void)[];
	},
	edit: (flush: () => void) => T,
): T {
	let sessions = removalBatches.get(args.db);
	const enclosing = sessions?.get(args.sessionId);
	if (enclosing) return edit(enclosing.flush);
	if (!sessions) {
		sessions = new Map();
		removalBatches.set(args.db, sessions);
	}
	let publishing = false;
	const batch: RemovalBatch = {
		saved: args.saved,
		planned: new Map(args.saved),
		requested: new Map(),
		pending: new Map(),
		flushed: false,
		flush() {
			if (batch.flushed) return;
			batch.persistPending();
			batch.flushed = true;
		},
		persistPending() {
			if (publishing || batch.pending.size === 0) return;
			const connection = args.db as unknown as {
				inTransaction?: boolean;
				isTransaction?: boolean;
			};
			if (
				connection.inTransaction !== true &&
				connection.isTransaction !== true
			)
				throw new Error(
					"Native removal publication requires a caller-owned transaction",
				);
			try {
				publishing = true;
				saveNativeToolInputs(args.db, args.sessionId, batch.pending);
				batch.pending.clear();
			} catch (cause) {
				// The edit callback may have changed its private transcript. Cleanup
				// must not expose those edits after the transaction rolls back.
				throw new PiToolRemovalBatchError(cause);
			} finally {
				publishing = false;
			}
		},
	};
	sessions.set(args.sessionId, batch);
	try {
		const result = withNativeReplayWriteBarrier(
			args.db,
			args.sessionId,
			batch.persistPending,
			() => edit(batch.flush),
		);
		if (batch.requested.size > 0 && !batch.flushed)
			throw new Error(
				"Native removal markers were not flushed in the caller's transaction",
			);
		const saved = args.saved;
		if (saved && batch.requested.size > 0) {
			const prior = new Map(
				[...batch.requested.keys()].map((id) => [id, saved.get(id)]),
			);
			args.rollbackObservations?.push(() => {
				for (const [id, value] of prior) {
					if (value === undefined) saved.delete(id);
					else saved.set(id, value);
				}
			});
			for (const [id, marker] of batch.requested) saved.set(id, marker);
		}
		return result;
	} finally {
		sessions.delete(args.sessionId);
	}
}

/** Replay frozen inputs first; publish new native bytes only after their write succeeds. */
export function applyNativeToolInputReplayPi(
	args: ReplayArgs & {
		changes: ReadonlyMap<number, ReadonlySet<string>>;
		canApply: boolean;
		/**
		 * Dropped calls this pass kept in place with the arguments the model
		 * wrote. Their native items keep the input the host gave them: the
		 * removal decision recorded for such a call would no longer match the
		 * call its message still carries.
		 */
		keptRealArgumentCalls?: ReadonlySet<string>;
		/**
		 * Calls whose result is only a reminder and is sent whole. An older
		 * release sent such a pair emptied and may have saved the replaced
		 * arguments here; they no longer apply once the call carries its own.
		 */
		wholeReminderCalls?: ReadonlySet<string>;
	},
	saved: ReadonlyMap<string, string>,
): number {
	if (saved.size === 0 && (!args.canApply || args.changes.size === 0)) return 0;
	const nextInputs = new Map<string, string>();
	const pending = new Map<number, Record<string, unknown>>();

	for (let index = 0; index < args.messages.length; index++) {
		const original = args.messages[index];
		if (
			!isRecord(original) ||
			original.role !== "assistant" ||
			!Array.isArray(original.content) ||
			original.providerPayload == null
		)
			continue;
		const calls = original.content.filter(
			(part): part is Record<string, unknown> =>
				isRecord(part) &&
				part.type === "toolCall" &&
				typeof part.id === "string",
		);
		let replay = original;
		for (const call of calls) {
			const input = saved.get(call.id as string);
			if (input === undefined) continue;
			if (args.keptRealArgumentCalls?.has(call.id as string)) continue;
			const parsed: unknown = JSON.parse(input);
			if (!isRecord(parsed))
				throw new Error("Invalid persisted native tool input");
			if (
				args.wholeReminderCalls?.has(call.id as string) &&
				isReplacedToolInput(parsed) &&
				!isReplacedToolInput(call.arguments)
			)
				continue;
			const candidate = { ...replay };
			rewriteNativeToolInput(candidate, call.id as string, parsed);
			if (candidate.providerPayload !== replay.providerPayload)
				replay = candidate;
		}
		args.messages[index] = replay;
		if (!args.canApply) continue;
		const changed = args.changes.get(index);
		if (!changed) continue;

		let next = replay;
		for (const call of calls) {
			const id = call.id as string;
			if (!changed.has(id) || !isRecord(call.arguments)) continue;
			let serialized: string | undefined;
			try {
				serialized = JSON.stringify(call.arguments);
			} catch {
				continue;
			}
			if (serialized === undefined || saved.get(id) === serialized) continue;
			// A removal marker is a decision, not an input: the arc was removed on a
			// priced pass. A pass that has to keep the pair (a model that needs tool
			// pairs beside its reasoning) rewrites the call's arguments to a sentinel;
			// freezing those here would erase the marker, and later Responses passes
			// could no longer remove the arc on a defer pass.
			if (saved.get(id) === NATIVE_TOOL_REMOVAL_MARKER) continue;
			const normalized: unknown = JSON.parse(serialized);
			if (!isRecord(normalized)) continue;
			const candidate = { ...next };
			rewriteNativeToolInput(candidate, id, normalized);
			if (candidate.providerPayload === next.providerPayload) continue;
			next = candidate;
			nextInputs.set(id, serialized);
		}
		if (next !== replay) pending.set(index, next);
	}

	if (nextInputs.size === 0) return 0;
	try {
		saveNativeToolInputs(args.db, args.sessionId, nextInputs);
	} catch (error) {
		sessionLog(
			args.sessionId,
			`native input activation failed; retaining previous replay: ${error instanceof Error ? error.message : String(error)}`,
		);
		return 0;
	}
	for (const [index, message] of pending) args.messages[index] = message;
	return nextInputs.size;
}

/** Native reasoning has its own durable decisions, independent of the local watermark. */
export function applyNativeReasoningReplayPi(
	args: ReplayArgs & {
		messageIdToMaxTag: ReadonlyMap<string, number>;
		stableId: (message: unknown, index: number) => string | undefined;
		localWatermark: number;
		budgetCutoff: number;
		omissionAllowed: boolean;
		canApply: boolean;
		detectAged: boolean;
	},
	saved: ReadonlySet<string>,
): number {
	if (!args.omissionAllowed) return 0;
	const cutoff = args.detectAged
		? Math.max(args.localWatermark, args.budgetCutoff)
		: args.localWatermark;
	const nextIds = new Set<string>();
	const pending = new Map<number, Record<string, unknown>>();

	for (let index = 0; index < args.messages.length; index++) {
		const original = args.messages[index];
		if (!isRecord(original) || original.role !== "assistant") continue;
		const id = args.stableId(original, index);
		// Positional fallback IDs drift before adoption; they cannot own durable replay.
		if (!id || id.startsWith("pi-msg-") || id.startsWith(SYNTH_USER_ID_PREFIX))
			continue;
		const replay = saved.has(id);
		const tag = args.messageIdToMaxTag.get(id) ?? 0;
		if (!replay && (!args.canApply || tag === 0 || tag > cutoff)) continue;
		const candidate = { ...original };
		if (clearNativeReasoning(candidate, true) !== "cleared") continue;
		if (replay) {
			args.messages[index] = candidate;
		} else {
			nextIds.add(id);
			pending.set(index, candidate);
		}
	}

	if (nextIds.size === 0) return 0;
	try {
		addNativeReasoningIds(args.db, args.sessionId, nextIds);
	} catch (error) {
		sessionLog(
			args.sessionId,
			`native reasoning activation failed; retaining previous replay: ${error instanceof Error ? error.message : String(error)}`,
		);
		return 0;
	}
	for (const [index, message] of pending) args.messages[index] = message;
	return nextIds.size;
}

/**
 * Freeze the same removal decisions that emergency measurement would request,
 * merging the replay envelope once instead of once per visible call. Publish
 * the in-memory markers only after commit; a failed batch leaves the ordinary
 * per-call authorization path (including its fail-closed behavior) unchanged.
 */
export function preparePiToolRemovalMeasurements(args: {
	db: ContextDatabase;
	sessionId: string;
	callIds: readonly string[];
	saved: Map<string, string> | undefined;
	canApply: boolean;
}): void {
	if (!args.saved || !args.canApply) return;
	const batch = removalBatches.get(args.db)?.get(args.sessionId);
	if (batch?.saved === args.saved) {
		for (const callId of args.callIds)
			authorizePiToolRemoval({ ...args, callId });
		return;
	}
	const requested = new Map<string, string>();
	for (const callId of args.callIds) {
		if (args.saved.get(callId) !== NATIVE_TOOL_REMOVAL_MARKER)
			requested.set(callId, NATIVE_TOOL_REMOVAL_MARKER);
	}
	if (requested.size === 0) return;
	try {
		args.db
			.transaction(() => {
				saveNativeToolInputs(args.db, args.sessionId, requested);
			})
			.immediate();
		for (const [callId, marker] of requested) args.saved.set(callId, marker);
	} catch {
		// The per-call path still distinguishes a prior skeleton from a new drop
		// and may retry if a competing writer has released the lock meanwhile.
	}
}

/**
 * Batch only within a caller-owned rendering transaction. Without that boundary,
 * retain per-call authorization so an interrupted renderer cannot authorize calls
 * it never reached. The caller must also restore its permission map on rollback.
 */
export function preparePiToolRemovalChecks(args: {
	db?: ContextDatabase;
	rows: readonly { tagNumber: number; callId: string | null }[];
	targets: ReadonlyMap<number, TagTarget>;
	messages: readonly unknown[];
	prepare: (callIds: readonly string[]) => void;
}): void {
	if (!args.db?.inTransaction || args.rows.length === 0) return;
	const occurrences = new Map<string, number>();
	for (const raw of args.messages) {
		if (!raw || typeof raw !== "object") continue;
		const message = raw as { role?: string; content?: unknown };
		if (message.role !== "assistant" || !Array.isArray(message.content))
			continue;
		for (const rawPart of message.content) {
			if (!rawPart || typeof rawPart !== "object") continue;
			const part = rawPart as { type?: string; id?: unknown };
			if (part.type === "toolCall" && typeof part.id === "string")
				occurrences.set(part.id, (occurrences.get(part.id) ?? 0) + 1);
		}
	}
	const requested: string[] = [];
	for (const row of args.rows) {
		if (row.callId === null || occurrences.get(row.callId) !== 1) continue;
		const target = args.targets.get(row.tagNumber);
		if (target?.requiresToolArcSkeleton || target?.canDrop?.() !== true)
			continue;
		if (
			!target.mutationParts?.some(
				({ part }) =>
					part !== null &&
					typeof part === "object" &&
					"kind" in part &&
					part.kind === "tool_use" &&
					"id" in part &&
					part.id === row.callId,
			)
		)
			continue;
		requested.push(row.callId);
	}
	// A call belongs to its containing assistant message, recorded in
	// tags.tool_owner_message_id. Batch authorization uses only toolCall.id, so
	// repeated IDs need per-call checks to avoid sharing one message's permission.
	if (requested.length) args.prepare(requested);
}

/**
 * Whether reading the session's native replay state failed on its content:
 * the stored document or one of its native lanes does not parse. Any other
 * failure (a busy or locked store, an I/O error) means the store could not be
 * read, which says nothing about what was recorded.
 */
export function isNativeReplayContentError(error: unknown): boolean {
	return (
		error instanceof ReplayDocumentError ||
		error instanceof PersistedReplayStateError
	);
}

/**
 * Whether a removal of the call's tool pair is recorded: in `saved` (the
 * session's recorded native tool inputs, as this pass read them) or in the
 * removal batch this pass has open over `saved`, whose records are written
 * before the batch ends but reach `saved` only after it. Reads nothing from
 * the store.
 */
export function hasRecordedPiToolRemoval(args: {
	db: ContextDatabase;
	sessionId: string;
	callId: string;
	saved: ReadonlyMap<string, string> | undefined;
}): boolean {
	if (!args.saved) return false;
	const batch = removalBatches.get(args.db)?.get(args.sessionId);
	if (
		batch?.saved === args.saved &&
		batch.planned.get(args.callId) === NATIVE_TOOL_REMOVAL_MARKER
	)
		return true;
	return args.saved.get(args.callId) === NATIVE_TOOL_REMOVAL_MARKER;
}

/**
 * What authorizePiToolRemoval would answer for a call, without recording a
 * removal. Measuring a candidate for a drop asks this: only a drop that is
 * actually chosen records its removal, because later passes replay a recorded
 * removal into the call's native history item even while the call is still
 * in the request. A write that would fail is not foreseen here; the chosen
 * drop then finds it and leaves the call as it is.
 */
export function probePiToolRemoval(args: {
	db: ContextDatabase;
	sessionId: string;
	callId: string;
	saved: ReadonlyMap<string, string> | undefined;
	canApply: boolean;
}): boolean {
	if (!args.saved) return false;
	if (hasRecordedPiToolRemoval(args)) return true;
	return args.canApply;
}

/** Freeze structural removal before touching either half of a Pi tool arc. */
export function authorizePiToolRemoval(args: {
	db: ContextDatabase;
	sessionId: string;
	callId: string;
	saved: Map<string, string> | undefined;
	canApply: boolean;
}): boolean | "defer" {
	if (!args.saved) return false;
	const batch = removalBatches.get(args.db)?.get(args.sessionId);
	if (batch?.saved === args.saved) {
		if (batch.planned.get(args.callId) === NATIVE_TOOL_REMOVAL_MARKER)
			return true;
		if (!args.canApply) return false;
		if (batch.flushed)
			throw new Error("Tool removal requested after lane publication");
		batch.planned.set(args.callId, NATIVE_TOOL_REMOVAL_MARKER);
		batch.requested.set(args.callId, NATIVE_TOOL_REMOVAL_MARKER);
		batch.pending.set(args.callId, NATIVE_TOOL_REMOVAL_MARKER);
		return true;
	}
	if (args.saved.get(args.callId) === NATIVE_TOOL_REMOVAL_MARKER) return true;
	if (!args.canApply) return false;
	try {
		saveNativeToolInputs(
			args.db,
			args.sessionId,
			new Map([[args.callId, NATIVE_TOOL_REMOVAL_MARKER]]),
		);
		args.saved.set(args.callId, NATIVE_TOOL_REMOVAL_MARKER);
		return true;
	} catch (error) {
		sessionLog(
			args.sessionId,
			`tool arc removal persistence failed; retaining pair: ${String(error)}`,
		);
		// A previously dropped legacy arc already served a skeleton. Replay
		// that shape, but do not turn a new drop into a fresh sentinel mutation.
		const priorDrop = args.db
			.prepare(
				"SELECT 1 FROM tags WHERE session_id = ? AND type = 'tool' AND message_id = ? AND status = 'dropped' LIMIT 1",
			)
			.get(args.sessionId, args.callId);
		return priorDrop ? false : "defer";
	}
}

import type { TagTarget } from "@magic-context/core/hooks/magic-context/tag-messages";
