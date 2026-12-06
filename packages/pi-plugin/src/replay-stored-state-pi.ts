import { getNativeReplayState } from "@magic-context/core/features/magic-context/storage-native-replay";
import { applyFlushedStatuses } from "@magic-context/core/hooks/magic-context/apply-operations";
import { DegradedPassRefusalError } from "@magic-context/core/hooks/magic-context/degraded-pass-refusal";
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
import { finishPiRichTextReplay } from "./rich-text-release-pi";
import {
	assertPiTagSnapshotReady,
	getPiPassTagSnapshotView,
} from "./tag-snapshot-pi";
import { createPiTranscript } from "./transcript-pi";

/*
 * Every resent request (the saved request with the host's newest messages
 * behind it, served instead of a pass's own output) goes through one
 * function: the writer-admission replay of a pass that cannot get the store's
 * writer, the held tag-identity replay, and the replay of a pass that failed.
 * A saved request can be older than the store: another Oh My Pi process, or
 * an earlier pass of this one, may have dropped a message since it was saved.
 * So the request is first brought up to the store's current drops (a read of
 * the drop status of the messages in it; no writer is needed, and the store's
 * write-ahead log lets the read run while another connection holds the
 * writer), then dropped rich rows lose their rich copy (G1), then signed
 * thinking behind a row whose bytes that changed is removed for this request
 * only (the G2 end rule, as a side pass applies it). Nothing is saved.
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
 * A stored drop on a held tag-identity replay that cannot be attributed to a
 * message of the saved request by its address: the request is not resent.
 */
export class PiReplayUnattributedDropError extends Error {
	constructor(count: number) {
		super(
			`${count} stored drop(s) cannot be attributed to a message of the saved request by address`,
		);
	}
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
	 * Tag numbers are being repaired (the held tag-identity replay): stored
	 * drops match only by message address, and a stored drop that matches by
	 * number alone stops the replay.
	 */
	byAddress?: boolean;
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
	const transcript = createPiTranscript(
		args.messages,
		sessionId,
		entryIds.map((id) => id ?? undefined),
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
	args.onStage?.("tagSnapshotCheck");
	assertPiTagSnapshotReady(db, sessionId);
	args.onStage?.("tagSnapshotSync");
	let tags: ReturnType<typeof getPiPassTagSnapshotView>;
	try {
		tags = getPiPassTagSnapshotView(db, sessionId);
	} catch (error) {
		throw new PiReplayStoreUnreadableError(error);
	}
	const drops = projectPiReplayDrops(transcript, tags, {
		byAddress: args.byAddress,
	});
	if (args.byAddress) {
		const byNumber = projectPiReplayDrops(transcript, tags).length;
		if (byNumber > drops.length)
			throw new PiReplayUnattributedDropError(byNumber - drops.length);
	}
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
	// fallback that may run while scheduled edits are deferred.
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
	});
	return {
		changed,
		recoveryIds,
		richRowsChanged: rich.rows,
		thinkingReleased: rich.released,
	};
}
