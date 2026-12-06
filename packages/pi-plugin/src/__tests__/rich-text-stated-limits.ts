/*
 * The stated limits of Magic Context's handling of Oh My Pi rich-text user
 * rows, as one list. The generated sequence test (rich-text-sequences.test.ts)
 * names its exceptions by these keys, and rich-text-stated-limits.test.ts
 * checks that the architecture page and the release notes carry each wording,
 * so the three cannot drift apart. `wording` is what a person sees.
 */
export const PI_RICH_TEXT_STATED_LIMITS = {
	restart: {
		name: "a restart, then the next main pass or a side pass before it",
		wording:
			"After Oh My Pi restarts, the first request (or a side question asked before it) can carry thinking that was produced while a rich-text message was still sent in Oh My Pi's own form, if that message is now sent with Magic Context's changes. This happens only when, before the restart, Magic Context had to send such a message as Oh My Pi holds it (another extension changed it while the request was being prepared, Magic Context could not match it, or a saved request was sent again). The provider rejects that one request; the next request leaves the old thinking out and goes through.",
	},
	warmProcess: {
		name: "a second warm process, until its first main pass",
		wording:
			"When a second Oh My Pi process already has the same session open, its first request after the other process sent a rich-text message in Oh My Pi's own form can carry thinking produced behind that form. The provider rejects that one request; the next request leaves the old thinking out and goes through.",
	},
	clockAhead: {
		name: "the clock was ahead when a block was made",
		wording:
			"If the computer's clock was ahead when the model answered and was set back later, thinking from that answer can be kept in front of a message Magic Context changed afterwards. The provider rejects that one request; the next request leaves the old thinking out and goes through.",
	},
	notFound: {
		name: "a rich row the pass cannot find is sent as the host holds it",
		wording:
			"A rich-text message that Magic Context cannot match to the message it began the request with (two messages with the same time and text that it cannot tell apart, or one another extension changes while the request is being prepared) is sent as Oh My Pi holds it: without its tag, and with its old text and reminders unshortened. A dropped message is still sent as its placeholder.",
	},
	replayUnreadable: {
		name: "a resent request while the store cannot be read",
		wording:
			"While Magic Context cannot read its store, a resent request is the one this process last sent; a message that another Oh My Pi process dropped since then is in it as it was.",
	},
} as const;

export type PiRichTextStatedLimit = keyof typeof PI_RICH_TEXT_STATED_LIMITS;
