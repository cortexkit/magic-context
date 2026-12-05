import {
	movePiRichTextRowsSettledAt,
	readPiRichTextRowsSettledAt,
	recordPiRichTextRowsSettledAt,
} from "@magic-context/core/features/magic-context/pi-rich-text-settled-at";
import type { Database } from "@magic-context/core/shared/sqlite";

/*
 * Whether a context pass settles a session's rich-text user rows
 * (rich-text-rows-pi.ts), and the session's settle time T that the release
 * of kept signed thinking compares stamps with (piRichTextRowsNeedRelease).
 *
 * The rule: once T exists, every pass settles, always. What a failed write can
 * cost is only kept thinking, never a row sent in an older form.
 *
 * T is stored before the first pass that settles: a main pass that finds no T
 * writes it, with the time the pass began, and settles only once the write is
 * durable. While no T exists nothing was ever settled, so a first write that
 * fails leaves the pass exactly as a pass before T: no row is settled, nothing
 * is released for this reason, and the next main pass tries again. So no
 * request is served with settled rows while T is missing, and a side pass,
 * which settles only once T exists, cannot put the host's form back in front
 * of thinking produced behind settled rows.
 *
 * A replayed request (the saved request with the host's newest messages
 * behind it, served when a pass fails, for example on a busy store) is not
 * settled, so thinking produced behind it carries a stamp after T while rows
 * in front of it were sent in the host's form. Such a replay sets a mark for
 * the session, in memory only. The next main pass first moves T to its own
 * start, through the same write-before-settle step, so the release covers
 * that thinking; the move clears the mark. A pass with the mark set that does
 * not move T (a side pass, which never writes T, or a main pass whose move
 * failed) settles and releases as if T were the present, which is what a
 * successful move releases, and keeps the mark. A restart loses the mark: the
 * thinking is then kept behind the changed rows, the provider can reject that
 * one request, and the thinking-binding recovery releases it on the next pass.
 */

interface PiRichTextSessionState {
	/** T as stored; absent until read or written. */
	settledAt?: number;
	/** A replay was served since T was last written. */
	replayed?: boolean;
}

const sessionsByDb = new WeakMap<
	Database,
	Map<string, PiRichTextSessionState>
>();

function sessionState(db: Database, sessionId: string): PiRichTextSessionState {
	let sessions = sessionsByDb.get(db);
	if (!sessions) {
		sessions = new Map();
		sessionsByDb.set(db, sessions);
	}
	let state = sessions.get(sessionId);
	if (!state) {
		state = {};
		sessions.set(sessionId, state);
	}
	return state;
}

/** T for the session: read once, then kept; an absent value is read again. */
export function piRichTextRowsSettledAt(
	db: Database,
	sessionId: string,
): number | undefined {
	const state = sessionState(db, sessionId);
	state.settledAt ??= readPiRichTextRowsSettledAt(db, sessionId);
	return state.settledAt;
}

/** A replayed request was served for the session: the next settle moves T. */
export function notePiRichTextReplayServed(
	db: Database,
	sessionId: string,
): void {
	sessionState(db, sessionId).replayed = true;
}

/** Whether a replay was served since T was last written (for tests). */
export function piRichTextReplayMarked(
	db: Database,
	sessionId: string,
): boolean {
	return sessionState(db, sessionId).replayed === true;
}

/** Tests only: forget the in-memory state, as a process restart does. */
export function forgetPiRichTextSettleStateForTests(db: Database): void {
	sessionsByDb.delete(db);
}

export interface PiRichTextSettleDecision {
	/** The settle step runs and the release rule may apply. */
	settle: boolean;
	/** The T the release rule compares stamps with on this pass. */
	settledAt: number | undefined;
	/**
	 * A main pass that settles after requests that sent rich rows unsettled: it
	 * wrote or moved T, or its move failed after a replay.
	 */
	firstAfterUnsettled: boolean;
	/** Set when a T write failed. */
	writeFailure?: string;
}

/**
 * Decided at the start of a pass of a session with rich-text user rows,
 * before any stage edits a message. With compaction off no stage changes a
 * user message, so there is nothing to settle and the rows go out as the host
 * holds them.
 */
export function decidePiRichTextSettle(args: {
	db: Database;
	sessionId: string;
	sideTurn: boolean;
	compactionOff: boolean;
	now: number;
}): PiRichTextSettleDecision {
	if (args.compactionOff)
		return { settle: false, settledAt: undefined, firstAfterUnsettled: false };
	const stored = piRichTextRowsSettledAt(args.db, args.sessionId);
	const state = sessionState(args.db, args.sessionId);
	if (args.sideTurn)
		return {
			settle: stored !== undefined,
			settledAt: stored !== undefined && state.replayed ? args.now : stored,
			firstAfterUnsettled: false,
		};
	if (stored !== undefined && !state.replayed)
		return { settle: true, settledAt: stored, firstAfterUnsettled: false };
	let settledAt: number | undefined;
	let failure = "the stored value did not read back";
	try {
		const written =
			stored === undefined
				? recordPiRichTextRowsSettledAt(args.db, args.sessionId, args.now)
				: movePiRichTextRowsSettledAt(args.db, args.sessionId, args.now);
		if (written)
			settledAt = readPiRichTextRowsSettledAt(args.db, args.sessionId);
	} catch (error) {
		failure = error instanceof Error ? error.message : String(error);
	}
	if (settledAt !== undefined) {
		state.settledAt = settledAt;
		state.replayed = false;
		return { settle: true, settledAt, firstAfterUnsettled: true };
	}
	// Nothing was ever settled: the pass stays a pass before T.
	if (stored === undefined)
		return {
			settle: false,
			settledAt: undefined,
			firstAfterUnsettled: false,
			writeFailure: failure,
		};
	// Earlier requests were settled, so this one settles too; with T not
	// moved it releases as a moved T would, and the mark stays for the next.
	return {
		settle: true,
		settledAt: args.now,
		firstAfterUnsettled: true,
		writeFailure: failure,
	};
}

// Sessions that already logged a failed T write: once per session.
const writeFailureReported = new Set<string>();

/** The warning for a failed T write, the first time per session. */
export function piRichTextSettleWriteFailureLine(
	sessionId: string,
	failure: string,
): string | undefined {
	if (writeFailureReported.has(sessionId)) return undefined;
	writeFailureReported.add(sessionId);
	return `rich text rows: the session's settle time could not be stored (${failure}); the next pass tries again`;
}
