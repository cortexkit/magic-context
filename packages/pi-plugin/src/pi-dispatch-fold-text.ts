import {
	PI_OMP_IMAGE_NOTE,
	PI_OMP_MEDIA_NOTE,
	piOmpContentTokens,
	piOmpUserTokens,
} from "./pi-dispatch-kiro";
import { matchPiKiroText, type PiKiroToken } from "./pi-dispatch-kiro-text";
import type { PiFoldedMessages } from "./pi-dispatch-omp-fold";
import { ompVersionBefore } from "./pi-harness-kind";

/*
 * Whether a tool result on the wire holds the messages the host folded into it.
 *
 * A folded message has no row, so the row count no longer shows that one is
 * missing. Its text is therefore read inside the result's text, with the reader
 * made for Kiro, whose requests join messages into one string as well: every
 * prepared text must be there, unchanged and in order. Two things are allowed:
 * text that Oh My Pi writes itself, such as a file's contents, is recognised by
 * its opening and closing tag only, and a placeholder that Oh My Pi puts in for
 * a password or key may stand where the prepared text has the real value. The
 * result's own text is not judged, as in any other request.
 */

function object(value: unknown): Record<string, unknown> | undefined {
	return value && typeof value === "object" && !Array.isArray(value)
		? (value as Record<string, unknown>)
		: undefined;
}

// What stands in a tool result for audio and video. Chat Completions writes
// nothing for a video, and up to 19.7.1 nothing for audio either.
const MEDIA_SLOT: PiKiroToken = {
	any: [
		[{ pattern: PI_OMP_MEDIA_NOTE }],
		[
			{
				pattern: /\((?:audio|video) attached in following user message[^)]*\)/y,
			},
		],
		[{ pattern: /\[\s*image\s*omitted\s*:[^\]]*\]/y }],
		[],
	],
};
// Notes that stand behind a whole message or a whole result instead of at the
// image: for images the host dropped to keep a provider's limit
// (pi-coding-agent session/provider-image-budget.ts clampContent), for a model
// without image input, and for a result with images and no text (pi-ai
// openai-completions.ts and openai-shared.ts).
const IMAGE_CLOSING: PiKiroToken = {
	any: [
		[],
		[{ pattern: /\[\s*(?:\d+\s*)?images?\s*omitted\s*:[^\]]*\]/y }],
		[{ literal: "(see attached image)" }],
	],
};
const HOST_ROWS: PiKiroToken = { hostRows: true };

const hasMedia = (message: Record<string, unknown>): boolean =>
	message.role === "fileMention" ||
	!!message.images ||
	(Array.isArray(message.content) &&
		message.content.some((block) => object(block)?.type !== "text"));

const withMedia = (tokens: readonly PiKiroToken[]): PiKiroToken[] =>
	tokens.map((token) =>
		"pattern" in token && token.pattern === PI_OMP_MEDIA_NOTE
			? MEDIA_SLOT
			: token,
	);

/** The texts a wire tool result can be read as, or none when it is unreadable. */
function wireTexts(content: unknown): string[] {
	// `compat.wrapToolResultJson`: the text inside {"output": ...} or, for a
	// failed call, {"error": ...} (openai-shared.ts wrapToolResultAsJson).
	const unwrap = (text: string): string => {
		if (!/^\{"(?:output|error)":"/.test(text)) return text;
		try {
			const [value, ...others] = Object.values(JSON.parse(text));
			return typeof value === "string" && !others.length ? value : text;
		} catch {
			return text;
		}
	};
	const blocks =
		typeof content === "string"
			? [content]
			: Array.isArray(content)
				? content.flatMap((value) => {
						const text = object(value)?.text;
						return typeof text === "string" ? [text] : [];
					})
				: undefined;
	if (!blocks) return [];
	return [...new Set([blocks.join("\n"), blocks.map(unwrap).join("\n")])];
}

/**
 * True when `content`, the output of a tool result on the wire, does not hold
 * the folded messages. `noteTexts` gives the exact texts of a message that is
 * the host's note on a stale tool result. `secrets` is shared by all rows of a
 * request. `imagesDropped` says that the request lacks images of this result or
 * of the folded messages; the host leaves a note for those it drops.
 */
export function piFoldedTextDiffers(
	content: unknown,
	{ result, messages }: PiFoldedMessages,
	ompHostVersion: string | undefined,
	noteTexts: (
		message: Record<string, unknown>,
	) => readonly string[] | undefined,
	secrets: Map<string, string>,
	imagesDropped: boolean,
): boolean {
	const folded: PiKiroToken[] = [];
	for (const message of messages) {
		const notes = noteTexts(message);
		try {
			folded.push(
				...(notes
					? [{ any: notes.map((note) => [{ own: note }]) }]
					: withMedia(piOmpUserTokens(message, false, ompHostVersion).tokens)),
				...(hasMedia(message) ? [IMAGE_CLOSING] : []),
				HOST_ROWS,
			);
		} catch {
			// The message has a block of a kind this plugin does not know. In a row
			// of its own its text would not be compared, so it is not compared here
			// either.
			return false;
		}
	}
	if ([result, ...messages].some(hasMedia)) folded.push(IMAGE_CLOSING);
	const layoutFree = ompVersionBefore(ompHostVersion, [19, 4, 0]);
	let own: PiKiroToken[] | undefined;
	try {
		own = [
			...withMedia(piOmpContentTokens(result.content, ompHostVersion).tokens),
			...(hasMedia(result) ? [IMAGE_CLOSING] : []),
		];
	} catch {
		// A block of a kind that is not known here. Its text is left to the
		// reading below, which starts at the first folded text.
	}
	const ownText = own?.[0] && "own" in own[0] ? own[0].own.trim() : undefined;
	return !wireTexts(content).some((wire) => {
		if (imagesDropped && !PI_OMP_IMAGE_NOTE.test(wire)) return false;
		if (
			own &&
			!matchPiKiroText(wire, [...own, HOST_ROWS, ...folded], {
				hostArea: false,
				layoutFree,
				secrets,
			})
		)
			return true;
		// The host or another extension can change a tool result after the context
		// hook, and such a change is not refused in other requests either. Then the
		// folded texts are looked for behind any text. When the result's text is
		// the prepared one, the reading above has already decided.
		if (own && (!ownText || wire.trim().startsWith(ownText))) return false;
		return !matchPiKiroText(wire, folded, {
			hostArea: true,
			layoutFree,
			secrets,
		});
	});
}
