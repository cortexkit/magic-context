import { isDeepStrictEqual } from "node:util";
import { PI_OMP_STEERING_TEMPLATE } from "./pi-dispatch-omp-user";
import {
	flattenPiRichText,
	piPlainRichTextPartText,
	piUserRowFromRichText,
} from "./rich-text-parts-pi";

/*
 * The expected text of a user row that Oh My Pi builds from `richText` in a
 * continued request (`previous_response_id`). After the settle step
 * (rich-text-rows-pi.ts) only a list holding a rendered atom is still sent this
 * way. The host's text for a list is the list's strings verbatim and in order,
 * with each atom's rendering between them (richTextToLlmText, pi-coding-agent
 * src/atoms/format.ts, identical in 19.4.2 to 19.4.4). The plugin returned the
 * list, so it knows every string exactly (its own tag label, markers, hints
 * and reminders, and the host's original strings) and does not know how the
 * host renders an image, a paste, a secret or a bound model mention. A row is
 * therefore matched by its strings, exactly and in order, anchored at the start
 * and the end of the text, with one non-empty gap where each run of
 * neighbouring rendered atoms stands. Nothing the plugin removed can come back
 * through a gap: the plugin never edits or drops a rendered atom, and a dropped
 * message has no list.
 */

type Token = { exact: string } | { gap: true };

/** Stands for the text of a rich row inside an encoded tail; see piChainDeltaMismatch. */
export class PiRichTextRowText {
	constructor(readonly tokens: readonly Token[]) {}
}

// Oh My Pi 19.4.x renders the interjection notice with its verbatim template
// engine: the text follows the template's head unchanged, except that
// whitespace-only lines at the text's edges are dropped (see
// piOmpRenderNotice). Rich rows exist only on these versions.
const STEERING_HEAD = PI_OMP_STEERING_TEMPLATE.slice(
	0,
	PI_OMP_STEERING_TEMPLATE.indexOf("{{message}}"),
);

/** The tokens of a rich row's text, or why its text cannot be predicted. */
export function piRichTextRowPattern(
	message: Record<string, unknown>,
): { tokens: Token[] } | { refusal: string } {
	const tokens: Token[] = [];
	for (const part of flattenPiRichText(message.richText)) {
		const plain = piPlainRichTextPartText(part);
		const last = tokens[tokens.length - 1];
		if (plain === undefined) {
			if (!last || !("gap" in last)) tokens.push({ gap: true });
		} else if (plain) {
			if (last && "exact" in last) last.exact += plain;
			else tokens.push({ exact: plain });
		}
	}
	if (!tokens.some((token) => "exact" in token))
		return { refusal: "it holds only atoms, so no string anchors it" };
	if (message.steering === true) {
		const first = tokens[0];
		const last = tokens[tokens.length - 1];
		// The notice template drops whitespace-only edge lines of the text; an
		// atom at an edge, or a blank edge line, makes the edge unpredictable.
		if (
			!("exact" in first) ||
			!("exact" in last) ||
			!/\S/.test(first.exact.split("\n")[0]) ||
			!/\S/.test(last.exact.split("\n").at(-1) ?? "")
		)
			return {
				refusal:
					"it is steered and an atom or a blank line stands at an edge of its text",
			};
		tokens[0] = { exact: STEERING_HEAD + first.exact };
	}
	return { tokens };
}

/** Undefined when `text` is a reading of `tokens`; otherwise where it fails. */
export function matchPiRichTextRow(
	tokens: readonly Token[],
	text: string,
): string | undefined {
	const strings = tokens.filter((token) => "exact" in token).length;
	let position = 0;
	let gap = false;
	let ordinal = 0;
	for (let index = 0; index < tokens.length; index += 1) {
		const token = tokens[index];
		if ("gap" in token) {
			gap = true;
			continue;
		}
		ordinal += 1;
		let at: number;
		if (!gap) at = text.startsWith(token.exact, position) ? position : -1;
		else if (index === tokens.length - 1) {
			// The last string ends the text.
			at = text.length - token.exact.length;
			if (at < position + 1 || !text.endsWith(token.exact)) at = -1;
		} else at = text.indexOf(token.exact, position + 1);
		if (at < 0)
			return `string ${ordinal} of ${strings} (length ${token.exact.length}) not found ${gap ? "after" : "at"} offset ${position} of a text of length ${text.length}`;
		position = at + token.exact.length;
		gap = false;
	}
	if (gap)
		return position < text.length
			? undefined
			: `no text for the trailing atom after offset ${position} of a text of length ${text.length}`;
	return position === text.length
		? undefined
		: `the text continues past its last string at offset ${position} of length ${text.length}`;
}

/**
 * Why a tail cannot be encoded because of a rich row, or undefined. `harmony`
 * models escape tokens across the whole text, which a gap could split.
 */
export function piRichTextTailRefusal(
	tail: readonly unknown[],
	harmony: boolean,
): string | undefined {
	for (const [index, value] of tail.entries()) {
		if (!piUserRowFromRichText(value)) continue;
		if (harmony)
			return `the user message at tail position ${index} is sent from rich text, which is not modelled for this model's escaping`;
		const pattern = piRichTextRowPattern(value as Record<string, unknown>);
		if ("refusal" in pattern)
			return `the user message at tail position ${index} is sent from rich text and ${pattern.refusal}`;
	}
	return undefined;
}

function holdsRowText(value: unknown): boolean {
	if (value instanceof PiRichTextRowText) return true;
	if (Array.isArray(value)) return value.some(holdsRowText);
	if (value && typeof value === "object")
		return Object.values(value).some(holdsRowText);
	return false;
}

export const PI_CHAIN_DELTA_DIFFERS =
	"delta differs from the prepared provider input tail";

function mismatch(
	expected: unknown,
	actual: unknown,
	item: number,
): string | undefined {
	if (expected instanceof PiRichTextRowText) {
		if (typeof actual !== "string") return PI_CHAIN_DELTA_DIFFERS;
		const failed = matchPiRichTextRow(expected.tokens, actual);
		return failed
			? `rich-text user row at tail item ${item} does not match: ${failed}`
			: undefined;
	}
	if (!holdsRowText(expected))
		return isDeepStrictEqual(expected, actual)
			? undefined
			: PI_CHAIN_DELTA_DIFFERS;
	if (Array.isArray(expected)) {
		if (!Array.isArray(actual) || actual.length !== expected.length)
			return PI_CHAIN_DELTA_DIFFERS;
		for (let index = 0; index < expected.length; index += 1) {
			const failed = mismatch(expected[index], actual[index], item);
			if (failed) return failed;
		}
		return undefined;
	}
	if (
		!actual ||
		typeof actual !== "object" ||
		Array.isArray(actual) ||
		Object.getPrototypeOf(actual) !== Object.prototype
	)
		return PI_CHAIN_DELTA_DIFFERS;
	const keys = Object.keys(expected as object);
	const actualKeys = Object.keys(actual);
	if (
		keys.length !== actualKeys.length ||
		!keys.every((key) => Object.hasOwn(actual, key))
	)
		return PI_CHAIN_DELTA_DIFFERS;
	for (const key of keys) {
		const failed = mismatch(
			(expected as Record<string, unknown>)[key],
			(actual as Record<string, unknown>)[key],
			item,
		);
		if (failed) return failed;
	}
	return undefined;
}

/**
 * Compare a prepared tail with the delta a continued request carries. A tail
 * without rich rows is compared exactly as before (deep strict equality).
 */
export function piChainDeltaMismatch(
	expected: readonly unknown[],
	actual: readonly unknown[],
): string | undefined {
	if (!holdsRowText(expected))
		return isDeepStrictEqual(expected, actual)
			? undefined
			: PI_CHAIN_DELTA_DIFFERS;
	if (actual.length !== expected.length) return PI_CHAIN_DELTA_DIFFERS;
	for (let index = 0; index < expected.length; index += 1) {
		const failed = mismatch(expected[index], actual[index], index);
		if (failed) return failed;
	}
	return undefined;
}
