import { isPrefixBoundThinkingModel } from "@magic-context/core/features/magic-context/overflow-detection";
import { applyPiProactiveThinkingStrip } from "./provider-error-recovery-pi";
import { asRecord, piPlainRichTextRendering } from "./rich-text-parts-pi";

/*
 * The first pass of a process on a session with rich-text rows, before this
 * process has a record of
 * the bytes it sent (rich-text-settle-time-pi.ts): the last request served
 * may have come from another process, or from this one before a restart, so
 * the process cannot tell from memory which bytes the kept signed thinking
 * was produced behind. The persisted last-good request (the saved request,
 * lkg_slots) holds the exact bytes of the last main request this session
 * captured, whichever process captured it, and a request is captured only
 * when it is about to be returned. It vouches for a kept block when a
 * successful reply to it is in this request (so the provider accepted the
 * blocks it carried): a block in front of the first message that differs
 * from the saved request was produced behind the same bytes, and so was a
 * block in the reply to it. Every other kept signed block is removed in this
 * pass (saved with the session's other omissions on a main pass, for this
 * request only on a side pass), and the pass reports the cache rewrite.
 * Without a saved request, or without a successful reply to it, nothing can
 * be vouched for and every kept signed block is removed once.
 */

function carriesSignedThinking(message: unknown): boolean {
	const source = asRecord(message);
	return (
		source?.role === "assistant" &&
		Array.isArray(source.content) &&
		source.content.some((part) => {
			const type = asRecord(part)?.type;
			return (
				type === "thinking" ||
				type === "redactedThinking" ||
				type === "redacted_thinking"
			);
		})
	);
}

/**
 * Whether `message` is a reply showing that the provider accepted the request
 * it answers: it is not an error, and it holds at least one block, which only
 * the provider's stream puts there. An aborted reply with a block was being
 * streamed, so the provider had accepted the request; an aborted reply with no
 * block may have been stopped before the provider looked at the request.
 */
function successfulReply(message: unknown): boolean {
	const source = asRecord(message);
	return (
		source?.role === "assistant" &&
		source.stopReason !== "error" &&
		source.errorMessage === undefined &&
		Array.isArray(source.content) &&
		source.content.length > 0
	);
}

/**
 * Fields Oh My Pi keeps on a message object that its conversion to a request
 * never reads: timing, usage and the context-size note of a reply. The host
 * keeps them in memory and in the session file, but not always both (a
 * successful reply holds `errorId: 0` in memory only, so the same reply read
 * back after a restart lacks it). Comparing them would make a restart look
 * like a changed request although the bytes sent are the same. The host lane
 * (omp-rich-text-host-only-fields.test.ts) runs the installed host's own
 * conversion and serializers to show that each of them leaves the request
 * unchanged. Any other field still counts, so a field a later host adds can
 * only remove more kept reasoning, never keep too much.
 */
export const PI_HOST_ONLY_MESSAGE_FIELDS = [
	"usage",
	"duration",
	"ttft",
	"completedAt",
	"contextSnapshot",
] as const;

function withoutHostOnlyFields(
	source: Record<string, unknown>,
): Record<string, unknown> {
	const rest = { ...source };
	for (const field of PI_HOST_ONLY_MESSAGE_FIELDS) delete rest[field];
	// An error id is a set of error flags; 0 sets none, so it reads the same as
	// no id at all. Any other value is compared.
	if (rest.errorId === 0) delete rest.errorId;
	return rest;
}

/**
 * The fields of a message object in one order (by name), at the top level
 * only. Oh My Pi can write a message's fields in another order after reading
 * the session file back (its model-agents notice does), and its conversion
 * reads a message's top-level fields by name, so their order never reaches a
 * request (packages/e2e-tests/tests/omp-rich-text-host-only-fields.test.ts
 * checks this with the installed host's conversion and serializers). Nested values keep their own order: an object below the top
 * level, such as a tool call's arguments, can be written into a request as it
 * is, so a different key order there is still a different message.
 */
function topLevelFieldsInOrder(
	source: Record<string, unknown>,
): Record<string, unknown> {
	const sorted: Record<string, unknown> = {};
	for (const key of Object.keys(source).sort()) sorted[key] = source[key];
	return sorted;
}

/**
 * A message as compared with the saved request, in the form the request
 * carries it: without the host-only fields above, its top-level fields in one
 * order. A user message whose rich copy holds only plain parts, rendered exactly as its single text part, is
 * sent by Oh My Pi 19.4.2 to 19.4.4 as that text whether or not the field is
 * there (the host lane's rich-text tests check it on every pinned version
 * with rich copies), so it compares as the message without the field: a
 * request an older build served without settling such rows still vouches.
 */
function comparable(message: unknown): string {
	const record = asRecord(message);
	if (!record) return JSON.stringify(message ?? null);
	const source = withoutHostOnlyFields(record);
	if (source?.role === "user" && source.richText) {
		const rendering = piPlainRichTextRendering(source.richText);
		const content = source.content;
		const texts =
			typeof content === "string"
				? [content]
				: Array.isArray(content)
					? content.flatMap((part) => {
							const block = asRecord(part);
							return block?.type === "text" ? [block.text] : [];
						})
					: [];
		if (
			rendering !== undefined &&
			texts.length === 1 &&
			texts[0] === rendering
		) {
			const { richText: _richText, ...rest } = source;
			return JSON.stringify(topLevelFieldsInOrder(rest));
		}
	}
	return JSON.stringify(topLevelFieldsInOrder(source));
}

/**
 * The index of the first message of `messages` whose kept thinking `saved`
 * cannot vouch for, and the work the comparison took.
 */
export function piRichTextFirstUnvouched(
	messages: readonly unknown[],
	saved: readonly unknown[] | undefined,
): { index: number; compared: number; bytes: number } {
	if (!saved || !successfulReply(messages[saved.length]))
		return { index: 0, compared: 0, bytes: 0 };
	let bytes = 0;
	for (let index = 0; index < saved.length; index += 1) {
		const current = comparable(messages[index]);
		const was = comparable(saved[index]);
		bytes += current.length + was.length;
		if (current !== was) return { index, compared: index + 1, bytes };
	}
	// The reply to the saved request was produced behind exactly its bytes.
	return { index: saved.length + 1, compared: saved.length, bytes };
}

export function releasePiRichTextFirstPass(args: {
	db: Parameters<typeof applyPiProactiveThinkingStrip>[0]["db"];
	sessionId: string;
	sideTurn: boolean;
	provider: string | undefined;
	model: string | undefined;
	messages: unknown[];
	entryIds: readonly (string | undefined)[];
	/** The saved request's messages, or undefined when there is none. */
	saved: readonly unknown[] | undefined;
	/** The session's settle time was stored before this pass began. */
	sentBefore: boolean;
	report: (line: string) => void;
}): { released: boolean; differs: boolean } {
	const vouched = piRichTextFirstUnvouched(args.messages, args.saved);
	// A turn after the reply to the saved request was served by a request
	// that was not captured (a resent one): its bytes cannot be compared.
	// Without a saved request, rows settled and sent before (T stored before
	// this pass) may have been sent otherwise: that is reported as a rewrite.
	// A new session has neither and reports none.
	const differs =
		args.saved === undefined
			? args.sentBefore
			: vouched.index < args.saved.length + 1 ||
				args.messages
					.slice(args.saved.length + 1)
					.some((message) => asRecord(message)?.role === "assistant");
	args.report(
		`rich text rows: first pass of this process on the session compared ${vouched.compared} message(s) (${vouched.bytes} bytes) with the saved request; kept reasoning is vouched for in front of message ${vouched.index}`,
	);
	if (!isPrefixBoundThinkingModel(args.provider, args.model))
		return { released: false, differs };
	const from = vouched.index;
	if (!args.messages.slice(from).some(carriesSignedThinking))
		return { released: false, differs };
	if (args.saved === undefined)
		args.report(
			"rich text rows: no saved request vouches for the kept reasoning; removing it once",
		);
	if (args.sideTurn) {
		for (const message of args.messages.slice(from)) {
			const source = asRecord(message);
			if (!carriesSignedThinking(message) || !Array.isArray(source?.content))
				continue;
			source.content = source.content.filter((part) => {
				const type = asRecord(part)?.type;
				return (
					type !== "thinking" &&
					type !== "redactedThinking" &&
					type !== "redacted_thinking"
				);
			});
		}
	} else
		applyPiProactiveThinkingStrip({
			db: args.db,
			sessionId: args.sessionId,
			messages: args.messages.slice(from),
			entryIds: args.entryIds.slice(from),
			provider: args.provider,
			model: args.model,
			cacheBustingPass: true,
			stripActiveTurn: true,
			requirePersistence: true,
			report: args.report,
		});
	return { released: true, differs: true };
}
