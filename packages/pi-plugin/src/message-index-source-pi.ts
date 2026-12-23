import type { BoundedMessageReconciliationSource } from "@magic-context/core/features/magic-context/message-index-async";
import type { Database } from "@magic-context/core/shared/sqlite";
import {
	isPiOrdinalAlignmentUnanchored,
	resolvePiOrdinalAlignment,
} from "./pi-ordinal-alignment";
import {
	convertEntriesToRawMessagePage,
	countPiRawMessages,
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
	const use = (branch: readonly unknown[] | undefined): boolean => {
		if (!branch) return false;
		const alignment = resolvePiOrdinalAlignment(db, sessionId, branch);
		// Stored positions that do not fit the branch would file messages wrongly.
		if (isPiOrdinalAlignmentUnanchored(alignment)) return false;
		entries = branch;
		offset = alignment.offset;
		return true;
	};
	const refresh = (): boolean => {
		current = use(readBranch());
		return current;
	};
	return {
		prepare: async () => refresh() || use(scheduledBranch),
		hasCurrentView: () => current,
		getCount: () => {
			refresh();
			return countPiRawMessages(entries, offset);
		},
		readPage: (_session, after, limit, watermark) =>
			convertEntriesToRawMessagePage(entries, after, limit, watermark, offset),
	};
}
