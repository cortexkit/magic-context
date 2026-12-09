/*
 * Whether this process has handed Oh My Pi a request, since its saved copy of
 * the last request was captured, whose bytes differ from what a resend of that
 * copy would send.
 *
 * A request resent while the store is busy goes out as the saved copy (with the
 * host's newest messages behind it), so kept signed reasoning in it is safe
 * only if every answer since the copy was captured was produced behind those
 * same bytes. Any other request served in between (the resend of a failed pass,
 * which brings the copy up to the store's drops, or a pass whose output could
 * not be saved as the new copy) can have given the model other bytes, and the
 * answer to it carries reasoning bound to them. A resend as saved then treats
 * the copy as stale and leaves every signed block out
 * (replay-stored-state-pi.ts).
 *
 * Every request the context handler returns passes through
 * notePiRequestHandedToHost once (context-handler.ts, the registered handler),
 * so the mark does not depend on which path built the request. A new saved
 * copy clears it. So does anything that drops the session's saved copy (a
 * session clear, or the cap on sessions held in memory): without a copy there
 * is nothing to resend as saved, and the next request is built afresh.
 *
 * The mark lives in this process's memory. A restarted process does not need
 * it: its first turn is not resent as saved, because the recovery fence makes
 * it build the request afresh (lkg-recovery-fence.ts in the shared core).
 * Behind that stands the rule for a process without a record of the requests
 * it sent (replay-stored-state-pi.ts, answeredBehindUncaptured).
 */

const servedOtherThanCopy = new Set<string>();
/** Requests captured as the saved copy when they were served. */
const capturedRequests = new WeakSet<object>();
/** For a resent request: the bytes a resend of the saved copy would send. */
const resendAsSavedForms = new WeakMap<object, string>();

/** The request `messages` is now the session's saved copy. */
export function notePiSavedCopyCaptured(
	sessionId: string,
	messages: object,
): void {
	servedOtherThanCopy.delete(sessionId);
	capturedRequests.add(messages);
}

/**
 * `messages` is a resent request; `asSaved` is the JSON of the saved copy with
 * the host's newest messages behind it, before anything was changed in it.
 */
export function notePiResendAsSavedForm(
	messages: object,
	asSaved: string,
): void {
	resendAsSavedForms.set(messages, asSaved);
}

/** A main request is handed to the host. */
export function notePiRequestHandedToHost(
	sessionId: string,
	messages: readonly unknown[],
): void {
	if (capturedRequests.has(messages)) return;
	const asSaved = resendAsSavedForms.get(messages);
	if (asSaved !== undefined && JSON.stringify(messages) === asSaved) return;
	servedOtherThanCopy.add(sessionId);
}

/**
 * Since the saved copy was captured, this process served a request whose
 * bytes differ from what a resend of the copy sends.
 */
export function piServedOtherThanSavedCopy(sessionId: string): boolean {
	return servedOtherThanCopy.has(sessionId);
}

/** The session's state is cleared, with its saved copy. */
export function clearPiResendCopyState(sessionId: string): void {
	servedOtherThanCopy.delete(sessionId);
}
