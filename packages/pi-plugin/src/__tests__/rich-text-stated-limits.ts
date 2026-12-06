/*
 * The stated limits of Magic Context's handling of Oh My Pi rich-text user
 * rows, as one list. The generated sequence test (rich-text-sequences.test.ts)
 * names its exceptions by these keys, and checks that the architecture page
 * and the release notes carry each wording word for word, so the three cannot
 * drift apart. `wording` is what a person sees, and it must be true for every
 * sequence the key excuses.
 */
export const PI_RICH_TEXT_STATED_LIMITS = {
	warmProcess: {
		name: "a second process already open on the session, after the other process served",
		wording:
			"Two Oh My Pi processes writing the same session: a process that did not send the request some kept thinking was produced behind can carry that thinking in front of a message whose bytes changed for a reason it cannot see, and that request does not report the cache rewrite. The provider rejects that one request; the next request leaves the old thinking out and goes through.",
	},
	clockAhead: {
		name: "the clock was ahead when a block was made",
		wording:
			"If the computer's clock was ahead when the model answered and was set back later, thinking from that answer can be kept in front of a message Magic Context changed afterwards. The provider rejects that one request; the next request leaves the old thinking out and goes through.",
	},
	notFound: {
		name: "a rich row the pass cannot find is sent as the host holds it",
		wording:
			"A rich-text message that Magic Context cannot match to the message it began the request with (two messages with the same time and text that it cannot tell apart, or one that another extension changed while this or an earlier request was being prepared) is sent as Oh My Pi holds it: without its tag, and with its old text and reminders unshortened. A dropped message is still sent as its placeholder.",
	},
	replayUnreadable: {
		name: "a resent request while the store cannot be read",
		wording:
			"While Magic Context cannot read its store, a resent request carries the saved request as it was: a message dropped since then, by this Oh My Pi process or another, is in it with its text, and it can carry reasoning in front of a message whose bytes changed, which the provider rejects once.",
	},
} as const;

export type PiRichTextStatedLimit = keyof typeof PI_RICH_TEXT_STATED_LIMITS;

/**
 * An open fault of the plugin that is not a limit of the rich-row handling
 * (every message has it, rich text or not) and has its own fix. The generated
 * test excuses it under this key until that fix lands; the person-facing
 * texts carry the same wording meanwhile.
 */
export const PI_RICH_TEXT_OPEN_FAULTS = {
	queuedDropFirstSentLater: {
		name: "a queued drop first carried out by a pass that is not the next served main pass",
		wording:
			"Until a separate fix ships: when a drop is carried out by a side question, by a turn that is then refused, just before Oh My Pi restarts, or by another Oh My Pi process writing the same session, later requests can still send the dropped message's text, and can keep reasoning made in front of it without reporting the cache rewrite, which the provider rejects once.",
	},
} as const;

/** Resent requests the plugin does not serve on purpose. */
export const PI_RICH_TEXT_RESEND_REFUSALS = {
	unplacedDrop: {
		name: "a stored drop of an id-less message that several messages of the saved request could be",
		wording:
			"When a stored drop belongs to one of several messages that were saved at the same moment without an id, Magic Context cannot tell which one it is and does not resend its saved request: a turn that could not be prepared is refused, and a turn waiting for the store keeps waiting.",
	},
} as const;
