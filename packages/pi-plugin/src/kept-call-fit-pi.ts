// When the outgoing fit check must run because of dropped tool calls that a
// pass keeps in place with the arguments the model wrote.
//
// Such a call used to be sent with a short `{"dropped": …}` marker for
// arguments; it is now sent with its real arguments once a removal of its
// pair is recorded (see createPiTranscript's keptCallKeepsRealArguments). A
// session that served the marker therefore sends a larger request in its
// older part, not only in its appended tail, and it can do so on a pass that
// has no rebuild permission and no pressure. The handler's other reasons to
// check the outgoing fit look at usage, the appended tail and rebuild
// signals, so none of them notices that growth.
//
// Each pass reports how many bytes of such arguments its request carries.
// The handler remembers that number per session, in process memory only, for
// the request it last returned. A pass whose number is larger than the
// remembered one, or that has a number above zero and nothing remembered
// (the first request of the session in this process), runs the fit check.
// Nothing is stored: after a restart the number is unknown, so the check
// runs. A steady pass compares two numbers.

const returnedBytesBySession = new Map<string, number>();

/** Size of a call's arguments as JSON, in UTF-8 bytes. */
export function keptCallArgumentBytes(args: unknown): number {
	try {
		return Buffer.byteLength(JSON.stringify(args) ?? "", "utf8");
	} catch {
		return 0;
	}
}

/**
 * Whether a request whose kept calls carry `bytes` of real arguments may be
 * larger than the last request returned for the session because of them.
 */
export function keptCallArgumentsMayHaveGrown(
	sessionId: string,
	bytes: number,
): boolean {
	const returned = returnedBytesBySession.get(sessionId);
	return returned === undefined ? bytes > 0 : bytes > returned;
}

/** Remember the number for the request the handler returns for the session. */
export function rememberReturnedKeptCallArguments(
	sessionId: string,
	bytes: number,
): void {
	returnedBytesBySession.set(sessionId, bytes);
}

/** Forget the session's number when the handler forgets the session. */
export function forgetReturnedKeptCallArguments(sessionId: string): void {
	returnedBytesBySession.delete(sessionId);
}
