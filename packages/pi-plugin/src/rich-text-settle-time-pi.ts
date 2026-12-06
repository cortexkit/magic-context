import {
	movePiRichTextRowsSettledAt,
	readPiRichTextRowsSettledAt,
	recordPiRichTextRowsSettledAt,
} from "@magic-context/core/features/magic-context/pi-rich-text-settled-at";
import type { Database } from "@magic-context/core/shared/sqlite";
import type { PiRichTextRowBytes } from "./rich-text-sent-bytes-pi";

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
 * successful move releases, and keeps the mark. A first write whose outcome is
 * unknown (it may have committed, but the read that confirms it failed) sets
 * the same mark: the pass goes out unsettled while a T may exist.
 *
 * The session also remembers the bytes each served main request sent for each
 * rich row (a digest per row, rich-text-sent-bytes-pi.ts), so the end of the
 * pass (rich-text-release-pi.ts) can release thinking and report a cache
 * rewrite when a row is about to be sent with other bytes than the last main
 * request sent it with, whatever the cause: a row the pass could not find and
 * then can, a list another extension changed, a drop first sent now. The
 * record is in memory: the first pass of a process on the session (after a
 * restart, or a second process) has none and compares with the saved request
 * instead (rich-text-first-pass-pi.ts). A process that does have a record
 * cannot see a request another process served since; that is the stated
 * limit of two processes open on one session: the provider rejects one
 * request, which arms the thinking-binding recovery, and the next request
 * goes out without the thinking.
 */

interface PiRichTextSessionState {
	/** T as stored; absent until read or written. */
	settledAt?: number;
	/**
	 * A request went out with rich rows unsettled since T was last written: a
	 * replay was served, or a first write whose outcome is unknown.
	 */
	replayed?: boolean;
	/** The digest of each rich row the last served main request sent (by row key). */
	sentDigests?: ReadonlyMap<string, string>;
	/** A served main request of this process recorded its rows' bytes. */
	bytesRecorded?: boolean;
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

/**
 * The bytes a served main request sent for each of its rich rows, replacing
 * what the request before recorded. Thinking produced behind that request
 * stands behind those bytes, so a later pass that sends one of those rows
 * with other bytes releases it and reports a cache rewrite. Called when the
 * request is about to be returned, so a pass that fails after its end step
 * records nothing. Side passes do not record: the answer to a side question
 * is not kept in the session.
 */
export function notePiRichTextRowBytes(
	db: Database,
	sessionId: string,
	rows: readonly PiRichTextRowBytes[],
): void {
	const state = sessionState(db, sessionId);
	state.sentDigests = new Map(rows.map((row) => [row.key, row.digest]));
	state.bytesRecorded = true;
}

/** The keys of the rows the last served main request recorded. */
export function piRichTextRecordedKeys(
	db: Database,
	sessionId: string,
): ReadonlySet<string> {
	return new Set(sessionState(db, sessionId).sentDigests?.keys() ?? []);
}

/** Whether a served main request of this process recorded its rows' bytes. */
export function piRichTextBytesRecorded(
	db: Database,
	sessionId: string,
): boolean {
	return sessionState(db, sessionId).bytesRecorded === true;
}

/**
 * Whether a rich row is about to be sent with other bytes than the last
 * served main request sent it with (see notePiRichTextRowBytes).
 */
export function piRichTextRowBytesChanged(
	db: Database,
	sessionId: string,
	rows: readonly PiRichTextRowBytes[],
): boolean {
	const state = sessionState(db, sessionId);
	const sent = state.sentDigests;
	// With no record yet the first pass of the process compares with the
	// saved request instead (rich-text-first-pass-pi.ts).
	if (!state.bytesRecorded || !sent) return false;
	return rows.some((row) => {
		const digest = sent.get(row.key);
		return digest !== undefined && digest !== row.digest;
	});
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
	/** T was stored before this pass began (rows were settled and sent before). */
	storedBefore?: boolean;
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
	const storedBefore = stored !== undefined;
	if (args.sideTurn)
		return {
			settle: stored !== undefined,
			settledAt: stored !== undefined && state.replayed ? args.now : stored,
			firstAfterUnsettled: false,
			storedBefore,
		};
	if (stored !== undefined && !state.replayed)
		return {
			storedBefore,
			settle: true,
			settledAt: stored,
			// A pass that wrote or moved T and then was not served left the last
			// request unsettled; the next pass sees that from its record of sent
			// bytes, or, as a process's first pass, from the saved request (and
			// with none, from T having been stored before it).
			firstAfterUnsettled: false,
		};
	let settledAt: number | undefined;
	let failure = "the stored value did not read back";
	let uncertain = false;
	try {
		const written =
			stored === undefined
				? recordPiRichTextRowsSettledAt(args.db, args.sessionId, args.now)
				: movePiRichTextRowsSettledAt(args.db, args.sessionId, args.now);
		if (written)
			settledAt = readPiRichTextRowsSettledAt(args.db, args.sessionId);
	} catch (error) {
		failure = error instanceof Error ? error.message : String(error);
		// The write may have committed before something after it failed (its
		// confirmation read, say), so a T may exist while this pass's request
		// goes out unsettled: thinking produced behind it must not count as
		// produced behind settled rows.
		uncertain = true;
	}
	if (settledAt !== undefined) {
		state.settledAt = settledAt;
		state.replayed = false;
		return { settle: true, settledAt, firstAfterUnsettled: true, storedBefore };
	}
	// Nothing was ever settled: the pass stays a pass before T (a dropped row
	// still goes out as its placeholder, and that change releases all kept
	// thinking at the end of the pass). An unknown outcome sets the mark, so a
	// T that did commit is moved by the next main pass and a side pass before
	// that releases as if T were now.
	if (stored === undefined) {
		if (uncertain) state.replayed = true;
		return {
			settle: false,
			settledAt: undefined,
			firstAfterUnsettled: false,
			writeFailure: failure,
		};
	}
	// Earlier requests were settled, so this one settles too; with T not
	// moved it releases as a moved T would, and the mark stays for the next.
	return {
		settle: true,
		settledAt: args.now,
		firstAfterUnsettled: true,
		writeFailure: failure,
		storedBefore,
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
