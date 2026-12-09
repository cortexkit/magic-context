import {
	findNewestPiAssistantEntryId,
	recordPendingPiTransformDecision,
} from "@magic-context/core/features/magic-context/transform-decision-log";

/*
 * A resent request (the saved request served instead of a pass's own output)
 * can go out without kept signed reasoning: drops brought in from the store
 * changed a message in front of it, or the copy is not the newest saved one
 * (rich-text-release-pi.ts, finishPiRichTextReplay). Removing that reasoning
 * changes bytes the provider has cached, so the provider rebuilds its cache
 * from the first removed block. A pass that changes cached bytes records that
 * as a cache-rewriting decision, which the next pass binds to the reply; a
 * resend records the same, so the rewrite is attributed like any other.
 */
export function reportPiResendThinkingRemoved(args: {
	sessionId: string;
	/** The session's branch entries, to find the newest reply before this request. */
	readBranchEntries: () => readonly unknown[] | null | undefined;
	path: "writer admission" | "held tag-identity repair" | "failed pass";
	log: (line: string) => void;
	publicationGuard?: () => void;
}): void {
	let entries: readonly unknown[] | null | undefined;
	try {
		entries = args.readBranchEntries();
	} catch {
		entries = undefined;
	}
	// The record is bound to the first reply after the newest one in the
	// branch now; without the branch it could be bound to an older reply, so
	// only the log line reports the rewrite.
	if (Array.isArray(entries))
		recordPendingPiTransformDecision(
			args.sessionId,
			{
				tsMs: Date.now(),
				decision: "unknown",
				materialized: false,
				materializeReason: null,
				systemHashPrev: null,
				systemHashNew: null,
				m0ModelKeyPrev: null,
				m0ModelKeyNew: null,
				emergency: false,
				droppedTokens: 0,
				droppedCount: 0,
				inputTokens: 0,
				bustedThisPass: true,
			},
			findNewestPiAssistantEntryId(entries),
			args.publicationGuard,
		);
	args.log(
		`resent request (${args.path}) goes out without kept signed reasoning; the provider cache is rewritten from the first removed block`,
	);
}
