import { readPiRichTextRowsSettledAt } from "@magic-context/core/features/magic-context/pi-rich-text-settled-at";
import { getNativeReplayState } from "@magic-context/core/features/magic-context/storage-native-replay";
import { applyFlushedStatuses } from "@magic-context/core/hooks/magic-context/apply-operations";
import { DegradedPassRefusalError } from "@magic-context/core/hooks/magic-context/degraded-pass-refusal";
import { getSlot } from "@magic-context/core/hooks/magic-context/lkg-slot";
import { recoveryReasoningPrefixes } from "@magic-context/core/shared/recovery-reasoning-prefix";
import type { Database } from "@magic-context/core/shared/sqlite";
import { buildPersistedDropTargets } from "@magic-context/core/shared/tag-transcript";
import {
	isPiAnthropicMessagesRoute,
	keptCallsKeepMarkerFor,
} from "./kept-call-route-pi";
import { NATIVE_TOOL_REMOVAL_MARKER } from "./native-replay-pi";
import {
	authorizePiToolRemoval,
	isNativeReplayContentError,
} from "./native-replay-state-pi";
import {
	piMessageTagNumbersByEntryId,
	projectPiReplayDrops,
} from "./pass-tag-projection-pi";
import { piServedOtherThanSavedCopy } from "./resend-copy-state-pi";
import { piUserRowFromRichText } from "./rich-text-parts-pi";
import { finishPiRichTextReplay } from "./rich-text-release-pi";
import { piRichTextBytesRecorded } from "./rich-text-settle-time-pi";
import {
	assertPiTagSnapshotReady,
	getPiPassTagSnapshotView,
} from "./tag-snapshot-pi";
import { createPiTranscript } from "./transcript-pi";

/*
 * Every resent request (the saved request with the host's newest messages
 * behind it, served instead of a pass's own output) goes through one
 * function: the writer-admission replay of a pass that cannot get the store's
 * writer, the held tag-identity replay (a pass that finds the store's tag
 * numbers being repaired by another writer, and so cannot trust them, resends
 * the saved request instead), and the replay of a pass that failed.
 *
 * The first two resend the saved request as it was saved (`asSaved`): the
 * store is busy as the turn begins, and waiting for it, or refusing the turn,
 * costs a person more than one request that still carries a message dropped
 * since; the next ordinary request sends its placeholder.
 *
 * The replay of a pass that failed brings the request up to the store's
 * current drops first, because that pass may itself have saved drops before it
 * failed (a read of the drop status of the messages in it; no writer is
 * needed, and the store's write-ahead log lets the read run while another
 * connection holds the writer). Dropped rich rows then lose their rich copy so
 * the host sends their placeholder. A drop that would change text in front of
 * kept reasoning refuses the replay (`lkg-reasoning-prefix-changed`), and so
 * does a stored drop of a message without an entry id that nothing placed: a
 * refused turn costs less than resent dropped text there.
 *
 * On every path, a copy of the saved request that is not the newest one
 * captured for the session (stale, below) is resent without its signed
 * thinking on a prefix-bound model. Nothing is saved.
 */

/** The store's tags could not be read while a resent request was prepared. */
export class PiReplayStoreUnreadableError extends Error {
	constructor(cause: unknown) {
		super(
			`the store could not be read for a resent request: ${cause instanceof Error ? cause.message : String(cause)}`,
			{ cause },
		);
	}
}

/**
 * A stored drop of a message without an entry id that several messages of
 * the saved request could be: the failed pass's request is not resent.
 */
export class PiReplayUnattributedDropError extends Error {
	constructor(count: number, detail = "") {
		super(
			`${count} stored drop(s) cannot be attributed to a message of the saved request${detail}`,
		);
	}
}

/**
 * Stored drops of messages without a session entry id. Their tags name the
 * message by a temporary `pi-msg-…-<timestamp>-<role>` id, and the message's
 * timestamp and role are its address until the host gives it an entry id:
 * - no message of the request has that timestamp and role: the message is
 *   newer than the saved request, which cannot carry it (nothing to do);
 * - a message with that timestamp already carries the drop's placeholder
 *   (nothing to do);
 * - exactly one message has that timestamp and role and no entry id: it gets
 *   the temporary id as its address, so the drop is placed there;
 * - otherwise (several such messages, or the one has an entry id of its
 *   own) the drop cannot be attributed and is counted in `unplaced`.
 * Returns the address of each message for the transcript.
 */
function placeFallbackDrops(
	tags: ReturnType<typeof getPiPassTagSnapshotView>,
	messages: readonly unknown[],
	entryIds: readonly (string | null | undefined)[],
): { addresses: (string | undefined)[]; unplaced: number; detail: string } {
	const addresses = entryIds.map((id) => id ?? undefined);
	let unplaced = 0;
	const counts: string[] = [];
	for (const tag of tags) {
		if (tag.type !== "message" || tag.status !== "dropped") continue;
		const id = /^(pi-msg-.*-(\d+)-([a-zA-Z]+)):p\d+$/.exec(tag.messageId);
		if (!id) continue;
		const [, address, stamp, role] = id;
		const same: number[] = [];
		let carried = false;
		for (let index = 0; index < messages.length; index += 1) {
			const row = messages[index] as {
				timestamp?: unknown;
				role?: unknown;
				content?: unknown;
			} | null;
			if (row?.timestamp !== Number(stamp)) continue;
			if (
				JSON.stringify(row.content ?? null).includes(
					`[dropped \u00a7${tag.tagNumber}\u00a7]`,
				)
			)
				carried = true;
			if (row.role === role) same.push(index);
		}
		if (same.length === 0 || carried) continue;
		const only = same.length === 1 ? same[0] : undefined;
		// Timestamp and role are the message's address until its tag is
		// re-keyed to the host's entry id; the transcript reads the tag by it.
		if (only !== undefined) addresses[only] = address;
		else {
			unplaced += 1;
			counts.push(`${stamp}/${role}: ${same.length} messages`);
		}
	}
	return {
		addresses,
		unplaced,
		detail: counts.length > 0 ? ` (${counts.join(", ")})` : "",
	};
}

/**
 * Whether the newest messages behind the saved request hold a turn answered
 * after the reply to it: that answer was produced behind a request that was
 * not captured (a resent one), whose bytes this copy does not hold.
 */
function answeredBehindUncaptured(
	messages: readonly unknown[],
	own: { piOutputEntryIds?: readonly unknown[]; jsonPrefix: string },
): boolean {
	let length = own.piOutputEntryIds?.length;
	if (length === undefined) {
		try {
			const parsed = JSON.parse(own.jsonPrefix) as unknown;
			length = Array.isArray(parsed) ? parsed.length : 0;
		} catch {
			return true;
		}
	}
	return messages
		.slice(length + 1)
		.some(
			(message) => (message as { role?: unknown } | null)?.role === "assistant",
		);
}

type SavedRequestRow =
	| { captured_at?: unknown; capture_sequence?: unknown; row_version?: unknown }
	| undefined;

function readSavedRequestRow(db: Database, sessionId: string): SavedRequestRow {
	return db
		.prepare(
			"SELECT captured_at, capture_sequence, row_version FROM lkg_slots WHERE session_id = ?",
		)
		.get(sessionId) as SavedRequestRow;
}

/**
 * Whether the request is resent from a stale copy of the saved request.
 * When the store holds no saved request any more (some process cleared it,
 * for example after a provider rejection of its reasoning), or holds one that
 * another process captured since, this process's copy is stale: a request
 * sent after it may have carried other bytes in front of the reasoning the
 * copy holds, so every signed block is removed for this request. The same
 * holds, in a session with rich-text rows, when this process has no record of
 * the requests it sent (its first pass since it started) and a turn behind
 * the copy was answered after the reply to it: that answer was produced
 * behind a resent request this copy does not hold, possibly by another
 * process. A process with its own record knows of its own resent requests
 * (the replay mark), and sessions without rich-text rows are not affected.
 */
function savedCopyIsStale(
	db: Database,
	sessionId: string,
	messages: readonly unknown[],
	stored: SavedRequestRow,
): boolean {
	const own = getSlot(sessionId);
	return (
		!stored ||
		!own ||
		Number(stored.captured_at) !== own.capturedAt ||
		(stored.capture_sequence ?? null) !== (own.captureSequence ?? null) ||
		(stored.row_version ?? null) !== (own.rowVersion ?? null) ||
		(!piRichTextBytesRecorded(db, sessionId) &&
			hasRichTextRows(db, sessionId, messages) &&
			answeredBehindUncaptured(messages, own))
	);
}

/** The session has rich-text rows: a settle time, or a rich row in the request. */
function hasRichTextRows(
	db: Database,
	sessionId: string,
	messages: readonly unknown[],
): boolean {
	return (
		readPiRichTextRowsSettledAt(db, sessionId) !== undefined ||
		messages.some(piUserRowFromRichText)
	);
}

export function applyPiStoredStateToReplay(args: {
	db: Database;
	sessionId: string;
	/** The saved request with the newest messages behind it; edited in place. */
	messages: unknown[];
	/** The host entry id of each message of `messages`, null where none. */
	entryIds: readonly (string | null | undefined)[];
	model: { provider?: string; api?: string; id?: string } | undefined;
	flushedToolTags: ReadonlySet<number> | undefined;
	/**
	 * Resend the saved request as it was saved (the writer-admission and held
	 * tag-identity replays): no stored drop is applied, no rich copy is
	 * removed, and only the stale-copy release below can change it.
	 */
	asSaved?: boolean;
	cause: unknown;
	onStage?: (stage: string) => void;
}): {
	/** Stored drops changed the plain copy of some message. */
	changed: boolean;
	/** The entry id of each message of `messages` after the rebuild. */
	recoveryIds: (string | null)[];
	richRowsChanged: number;
	thinkingReleased: boolean;
} {
	const { db, sessionId, entryIds } = args;
	if (args.asSaved) {
		// Only the saved request's own row is read: no tag, no drop.
		args.onStage?.("staleCopyCheck");
		let stored: SavedRequestRow;
		try {
			stored = readSavedRequestRow(db, sessionId);
		} catch (error) {
			throw new PiReplayStoreUnreadableError(error);
		}
		// In a session with rich-text rows, a copy behind which this process
		// has since served other bytes is stale too: an answer to that request
		// carries reasoning bound to bytes this resend does not send
		// (resend-copy-state-pi.ts).
		const rich = finishPiRichTextReplay({
			messages: args.messages,
			provider: args.model?.provider,
			model: args.model?.id,
			stale:
				savedCopyIsStale(db, sessionId, args.messages, stored) ||
				(piServedOtherThanSavedCopy(sessionId) &&
					hasRichTextRows(db, sessionId, args.messages)),
			asSaved: true,
		});
		return {
			changed: false,
			recoveryIds: entryIds.map((id) => id ?? null),
			richRowsChanged: 0,
			thinkingReleased: rich.released,
		};
	}
	args.onStage?.("reasoningPrefixCheck");
	const reasoningPrefixes = recoveryReasoningPrefixes(args.messages, "content");
	args.onStage?.("transcriptBuild");
	const flushedToolTags = isPiAnthropicMessagesRoute(
		args.model?.provider,
		args.model?.api,
	)
		? undefined
		: args.flushedToolTags;
	// Kept drops on the saved request follow the same rule as an ordinary
	// pass: real arguments when a removal of the pair is recorded. The records
	// are read once, and only when a kept drop asks; records that do not parse
	// leave the marker, as on an ordinary pass. A saved request that already
	// carries the marker no longer holds the arguments, so it is sent with the
	// marker as it was saved.
	let removals: ReadonlyMap<string, string> | null | undefined;
	const removalRecorded = (callId: string): boolean => {
		if (removals === undefined) {
			try {
				removals = getNativeReplayState(db, sessionId).toolInputs;
			} catch (error) {
				// As on an ordinary pass, only content that does not parse keeps
				// the marker; a store that cannot be read fails this replay.
				if (!isNativeReplayContentError(error)) throw error;
				removals = null;
			}
		}
		return removals?.get(callId) === NATIVE_TOOL_REMOVAL_MARKER;
	};
	args.onStage?.("tagSnapshotCheck");
	assertPiTagSnapshotReady(db, sessionId);
	args.onStage?.("tagSnapshotSync");
	let tags: ReturnType<typeof getPiPassTagSnapshotView>;
	let stored: SavedRequestRow;
	try {
		tags = getPiPassTagSnapshotView(db, sessionId);
		stored = readSavedRequestRow(db, sessionId);
	} catch (error) {
		throw new PiReplayStoreUnreadableError(error);
	}
	const stale = savedCopyIsStale(db, sessionId, args.messages, stored);
	const placed = placeFallbackDrops(tags, args.messages, entryIds);
	if (placed.unplaced > 0)
		throw new PiReplayUnattributedDropError(placed.unplaced, placed.detail);
	const transcript = createPiTranscript(
		args.messages,
		sessionId,
		placed.addresses,
		{
			preserveReasoningToolArcs:
				args.model?.api !== "openai-codex-responses" &&
				args.model?.api !== "openai-responses",
			keptCallKeepsRealArguments: keptCallsKeepMarkerFor(args.model?.provider)
				? undefined
				: removalRecorded,
			authorizeToolRemoval: (callId) =>
				authorizePiToolRemoval({
					db,
					sessionId,
					callId,
					saved: getNativeReplayState(db, sessionId).toolInputs,
					canApply: false,
				}),
		},
	);
	const drops = projectPiReplayDrops(transcript, tags);
	args.onStage?.("storedDropApplication");
	const changed = applyFlushedStatuses(
		sessionId,
		db,
		buildPersistedDropTargets(transcript, drops, {
			allowReasoningPrefixRewrite: true,
		}),
		drops,
		flushedToolTags,
	);
	const working = transcript.getWorkingMessages();
	transcript.commit();
	const idsByOutput = new Map<unknown, string | null>(
		working.map((message, index) => [message, entryIds[index] ?? null]),
	);
	transcript.finalizeToolRemovals();
	// Applying already stored drops does not authorize new history edits.
	// Removing every thinking block needs a successful rebuild that also
	// persists those omissions. Refuse here instead of removing thinking on a
	// fallback that may run while scheduled edits are deferred. This refusal
	// (`lkg-reasoning-prefix-changed`) is reachable only from the replay of a
	// failed pass, as before rich-text rows existed: the writer-admission and
	// held tag-identity replays resend as saved and return above.
	args.onStage?.("reasoningPrefixCheck");
	if (
		JSON.stringify(recoveryReasoningPrefixes(args.messages, "content")) !==
		JSON.stringify(reasoningPrefixes)
	)
		throw new DegradedPassRefusalError("lkg-reasoning-prefix-changed", {
			cause: args.cause,
		});
	args.onStage?.("replayRebuild");
	const recoveryIds = args.messages.map(
		(message) => idsByOutput.get(message) ?? null,
	);
	// A rich row's plain copy now carries the store's drops; the host must
	// build its row from that copy, and thinking produced behind its earlier
	// bytes must not stand behind the new ones.
	const ownTags = piMessageTagNumbersByEntryId(tags);
	const rich = finishPiRichTextReplay({
		messages: args.messages,
		entryIds: recoveryIds,
		provider: args.model?.provider,
		model: args.model?.id,
		ownTags: (index) => ownTags(recoveryIds[index]),
		stale,
	});
	return {
		changed,
		recoveryIds,
		richRowsChanged: rich.rows,
		thinkingReleased: rich.released,
	};
}
