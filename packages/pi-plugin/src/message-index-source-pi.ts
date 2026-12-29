import type {
	BoundedMessageReconciliationSource,
	ReadSingleMessage,
} from "@magic-context/core/features/magic-context/message-index-async";
import type {
	RawMessage,
	RawMessageLeadIn,
} from "@magic-context/core/hooks/magic-context/read-session-raw";
import type { Database } from "@magic-context/core/shared/sqlite";
import {
	isPiOrdinalAlignmentUnanchored,
	resolvePiOrdinalAlignment,
} from "./pi-ordinal-alignment";
import {
	countPiRawMessages,
	iterateEntriesToRawMessageRange,
	outlineEntriesAsRawMessages,
	readPiMessagesBefore,
} from "./read-session-pi";

/**
 * A Pi session's history for the background work of the message search index.
 *
 * That work starts long after the event that scheduled it: up to two minutes after
 * a start of Pi, and behind other work of the session. Messages that ended in the
 * meantime are in the index already. So the branch is read again whenever a run asks
 * for its length, which it does first.
 *
 * `scheduledBranch` is the branch at the time of scheduling. It stands in when the
 * present branch cannot be read, and `hasCurrentView` then says so. Without it the
 * source is not ready in that case.
 */
export function createPiIndexSource(
	db: Database,
	sessionId: string,
	readBranch: () => readonly unknown[] | undefined,
	scheduledBranch?: readonly unknown[],
): BoundedMessageReconciliationSource {
	let entries: readonly unknown[] = [];
	let offset = 0;
	let current = false;
	let ids: string[] | undefined;
	let fallback = scheduledBranch;
	let stream: Generator<RawMessage> | undefined;
	let lastOrdinal = 0;
	let lastId = "";
	let pageLeadIn:
		| { ordinal: number; id: string; previousId: string }
		| undefined;
	const reset = () => {
		stream?.return(undefined);
		stream = undefined;
		lastOrdinal = 0;
		lastId = "";
		pageLeadIn = undefined;
	};
	const use = (branch: readonly unknown[] | undefined): boolean => {
		if (!branch) return false;
		const alignment = resolvePiOrdinalAlignment(db, sessionId, branch);
		// Stored positions that do not fit the branch would file messages wrongly.
		if (isPiOrdinalAlignmentUnanchored(alignment)) return false;
		entries = branch;
		offset = alignment.offset;
		ids = undefined;
		reset();
		return true;
	};
	const refresh = (): boolean => {
		current = use(readBranch());
		return current;
	};
	return {
		prepare: async () => refresh() || use(fallback),
		hasCurrentView: () => current,
		discardReadView: () => {
			reset();
			entries = [];
			ids = undefined;
			fallback = undefined;
		},
		getCount: () => {
			refresh();
			return countPiRawMessages(entries, offset);
		},
		readPage: (_session, after, limit, watermark) => {
			const start = Math.max(0, Math.floor(after));
			const end = Math.min(
				Math.floor(watermark),
				start + Math.max(1, Math.floor(limit)),
			);
			if (end <= start) {
				reset();
				return [];
			}
			// Keep the iterator between adjacent pages. A retry or non-adjacent
			// read starts with the normal walk, including one row for its lead-in.
			if (!stream || start !== lastOrdinal) {
				reset();
				stream = iterateEntriesToRawMessageRange(
					entries,
					Math.max(0, start - 1),
					Number.POSITIVE_INFINITY,
					Number.POSITIVE_INFINITY,
					offset,
				);
				if (start > 0) {
					const previous = stream.next().value;
					if (!previous) {
						reset();
						return [];
					}
					lastOrdinal = previous.ordinal;
					lastId = previous.id;
				}
			}
			const previousId = lastId;
			const page: RawMessage[] = [];
			for (let ordinal = start + 1; ordinal <= end; ordinal++) {
				const next = stream.next().value;
				if (!next) {
					reset();
					break;
				}
				page.push(next);
				lastOrdinal = next.ordinal;
				lastId = next.id;
			}
			const first = page[0];
			pageLeadIn = first
				? { ordinal: first.ordinal, id: first.id, previousId }
				: undefined;
			return page;
		},
		// One walk over the branch serves every step that compares ids.
		readIds: (_session, after, limit) => {
			ids ??= outlineEntriesAsRawMessages(entries, offset).map(
				(message) => message.id,
			);
			return ids.slice(after, after + limit);
		},
		readBefore: (_session, message, distance) => {
			if (
				distance === 1 &&
				pageLeadIn?.ordinal === message.ordinal &&
				pageLeadIn.id === message.id
			) {
				// Leading slots without a message ID cannot establish a predecessor.
				if (!message.id || (!pageLeadIn.previousId && message.ordinal > 1))
					return null;
				return { previousId: pageLeadIn.previousId || undefined, between: [] };
			}
			return readPiMessagesBefore(entries, message, distance);
		},
		branchIds: () => {
			const branch = readBranch() ?? fallback;
			return (
				branch &&
				outlineEntriesAsRawMessages(branch).map((message) => message.id)
			);
		},
	};
}

/**
 * One message of a Pi session for a live write. The branch is read when the write
 * runs, so the message, its position and what is in front of it belong together.
 */
export function createPiMessageSource(
	db: Database,
	sessionId: string,
	readBranch: () => readonly unknown[] | undefined,
	convert: (
		branch: readonly unknown[],
		ordinalOffset: number,
	) => RawMessage | null,
): ReadSingleMessage {
	let branch: readonly unknown[] | undefined;
	const read = (): RawMessage | null => {
		branch = readBranch();
		if (!branch) return null;
		// The index files messages under stored ordinals; while those cannot be
		// placed on this branch the message waits for a later index run.
		const alignment = resolvePiOrdinalAlignment(db, sessionId, branch);
		return isPiOrdinalAlignmentUnanchored(alignment)
			? null
			: convert(branch, alignment.offset);
	};
	const readBefore = (
		_session: string,
		message: RawMessage,
		distance: number,
	): RawMessageLeadIn | null =>
		branch ? readPiMessagesBefore(branch, message, distance) : null;
	return Object.assign(read, { readBefore });
}
