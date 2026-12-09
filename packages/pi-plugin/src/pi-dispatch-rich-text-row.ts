import { isDeepStrictEqual } from "node:util";
import {
	PI_OMP_STEERING_TEMPLATE,
	piOmpRenderNotice,
} from "./pi-dispatch-omp-user";
import { ompVersionBefore } from "./pi-harness-kind";
import {
	flattenPiRichText,
	piPlainRichTextPartText,
	piUserRowFromRichText,
} from "./rich-text-parts-pi";

/*
 * The expected text of a user row that Oh My Pi builds from `richText` in a
 * continued request (`previous_response_id`). After the settle step
 * (rich-text-rows-pi.ts) only a kept list (one holding a rendered atom, or a
 * plain list whose `content` was not its rendering) is still sent this way.
 * The host's text for a list is the list's strings verbatim and in order,
 * with each atom's rendering between them (richTextToLlmText, pi-coding-agent
 * src/atoms/format.ts). The plugin returned the list, so it knows every string
 * exactly (its own tag label, markers, hints and reminders, and the host's
 * original strings). An atom is matched by the outline of the element the host
 * renders for it, with the parts the plugin can read from the atom pinned.
 * Everything outside the outlines is exact and the text is read from start to
 * end with no search, so no character next to an atom goes unchecked.
 */

type Token =
	| { exact: string }
	/** A self-closing element: `open`, then text without `>`, then `/>`. */
	| { open: string; selfClosing: true }
	/** An element with a body: `open`, free text, then `close` (leftmost). */
	| { open: string; close: string };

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

const MODEL_AGENT = /^m([1-9][0-9]*)$/;
const LITERAL_ATTRIBUTE = /^[A-Za-z0-9_.:-]+$/;

/*
 * The elements richTextToLlmText renders for the atoms it does not copy
 * through, built by formatWireXmlTag (pi-coding-agent src/atoms/format.ts and
 * src/atoms/wire-reference.ts, byte-identical in 19.4.2, 19.4.3 and 19.4.4):
 * `<TAG` and each defined attribute as ` key="value"` in order, then `/>`, or
 * `>\n`, the body and `\n</TAG>`. The id is pinned from the atom; the other
 * attributes (size, path, name) are free inside the element. A host that
 * changes an element's name or form makes such a row fail to match, so a
 * continued request carrying it is stopped until this table is taught.
 */
function outline(node: Record<string, unknown>): Token | { refusal: string } {
	const id = (value: unknown) => ` id="${String(value)}"`;
	switch (node.type) {
		case "image":
			return { open: `<IMG${id(node.ref ?? node.n)}`, selfClosing: true };
		case "video":
			return { open: `<VID${id(node.ref ?? node.n)}`, selfClosing: true };
		case "paste":
			return node.wrapped
				? { open: `<ATT${id(node.ref ?? node.n)}>\n`, close: "\n</ATT>" }
				: { refusal: "it holds a paste the host inlines without an element" };
		case "model": {
			const agent = typeof node.agent === "string" ? node.agent : undefined;
			const number = agent ? MODEL_AGENT.exec(agent)?.[1] : undefined;
			let open = `<MDL${number ? id(number) : ""}`;
			if (agent && LITERAL_ATTRIBUTE.test(agent)) open += ` agent="${agent}"`;
			return { open, selfClosing: true };
		}
		case "secret":
			return {
				refusal:
					"it holds a secret mention, whose text depends on the session's obfuscator",
			};
		default:
			return {
				refusal: "it holds an atom kind whose rendering is not modelled",
			};
	}
}

/** The tokens of a rich row's text, or why its text cannot be predicted. */
export function piRichTextRowPattern(
	message: Record<string, unknown>,
): { tokens: Token[] } | { refusal: string } {
	const tokens: Token[] = [];
	for (const part of flattenPiRichText(message.richText)) {
		const plain = piPlainRichTextPartText(part);
		const last = tokens[tokens.length - 1];
		if (plain === undefined) {
			const element = outline(part as Record<string, unknown>);
			if ("refusal" in element) return element;
			tokens.push(element);
		} else if (plain) {
			if (last && "exact" in last) last.exact += plain;
			else tokens.push({ exact: plain });
		}
	}
	if (tokens.length === 0) return { refusal: "its text is empty" };
	if (message.steering === true) return { tokens: steered(tokens) };
	return { tokens };
}

/*
 * A steered row: Oh My Pi wraps the rendered text of the whole list
 * (richTextToLlmText, after every atom is rendered) in the interjection notice
 * (pi-coding-agent session/messages.ts, convertOne case "user":
 * renderSteeringEnvelope(projected); byte-identical in 19.4.2 to 19.4.4). Its
 * template engine drops whitespace-only lines at the edges of that text and
 * keeps every other line byte for byte (piOmpRenderNotice). Every line that
 * holds part of an atom's element also holds its non-blank `<` or `>` edge, so
 * only lines inside the exact strings at the two ends can be dropped: the
 * first string loses its leading blank lines and the last its trailing ones.
 */
function steered(tokens: Token[]): Token[] {
	const only = tokens.length === 1 ? tokens[0] : undefined;
	if (only && "exact" in only)
		return [
			{
				exact: piOmpRenderNotice(
					PI_OMP_STEERING_TEMPLATE,
					"{{message}}",
					only.exact,
				),
			},
		];
	const result = [...tokens];
	const first = result[0];
	if ("exact" in first) {
		let text = first.exact;
		for (
			let cut = text.indexOf("\n");
			cut >= 0 && !/\S/.test(text.slice(0, cut));
			cut = text.indexOf("\n")
		)
			text = text.slice(cut + 1);
		result[0] = { exact: text };
	}
	const lastIndex = result.length - 1;
	const last = result[lastIndex];
	if ("exact" in last) {
		let text = last.exact;
		for (
			let cut = text.lastIndexOf("\n");
			cut >= 0 && !/\S/.test(text.slice(cut + 1));
			cut = text.lastIndexOf("\n")
		)
			text = text.slice(0, cut);
		result[lastIndex] = { exact: text };
	}
	const kept = result.filter((token) => !("exact" in token) || token.exact);
	const head = kept[0];
	if (head && "exact" in head) kept[0] = { exact: STEERING_HEAD + head.exact };
	else kept.unshift({ exact: STEERING_HEAD });
	return kept;
}

/*
 * A row matches when some reading of its text follows the tokens. Exact strings
 * and self-closing elements have one possible position each. Only a wrapped
 * paste's body is free text (the user's paste, which the plugin never edits),
 * so only a paste's closing delimiter can stand at more than one place: the
 * body may itself contain "\n</ATT>". Each candidate closer is tried in order
 * and the rest of the pattern is read after it. The work is bounded: at most
 * PI_RICH_TEXT_MAX_PASTE_CLOSERS candidates per paste and
 * PI_RICH_TEXT_MAX_MATCH_STEPS steps per row; over either bound the row has
 * no plan and the continued request is stopped.
 *
 * Accepting any reading is safe. Every reading holds all strings of the
 * returned list in order, anchored at both ends, so it can differ from the
 * host's true row only between a paste's opening tag and one of its closing
 * tags; the host puts text there only when its own list holds it inside the
 * message, and the plugin never changes text inside a kept list (it adds only
 * in front and behind, and a drop removes the list), so no edit of the plugin
 * can hide there.
 */
export const PI_RICH_TEXT_MAX_PASTE_CLOSERS = 64;
export const PI_RICH_TEXT_MAX_MATCH_STEPS = 4096;

/**
 * Undefined when `text` is a reading of `tokens`; otherwise where it fails.
 * With `prefix`, text after the last token is allowed (the session-content
 * test, where a copy may carry additions behind the message).
 */
export function matchPiRichTextRow(
	tokens: readonly Token[],
	text: string,
	options: { prefix?: boolean } = {},
): string | undefined {
	let steps = 0;
	let bound: string | undefined;
	let failure: string | undefined;
	const fail = (message: string) => {
		failure ??= message;
		return false;
	};
	const read = (from: number, at: number): boolean => {
		if (++steps > PI_RICH_TEXT_MAX_MATCH_STEPS) {
			bound = `more than ${PI_RICH_TEXT_MAX_MATCH_STEPS} matching steps`;
			return false;
		}
		let position = at;
		for (let index = from; index < tokens.length; index += 1) {
			const token = tokens[index];
			const where = `part ${index + 1} of ${tokens.length}`;
			if ("exact" in token) {
				if (!text.startsWith(token.exact, position))
					return fail(
						`${where} (a string of length ${token.exact.length}) does not match at offset ${position} of a text of length ${text.length}`,
					);
				position += token.exact.length;
				continue;
			}
			if (!text.startsWith(token.open, position))
				return fail(
					`${where} (an atom's element) does not open at offset ${position} of a text of length ${text.length}`,
				);
			const start = position + token.open.length;
			if ("selfClosing" in token) {
				const end = text.indexOf(">", start);
				if (end < start + 1 || text[end - 1] !== "/")
					return fail(
						`${where} (an atom's element) does not close after offset ${start} of a text of length ${text.length}`,
					);
				position = end + 1;
				continue;
			}
			// A paste body is free: try each closer in order.
			let search = start;
			for (let tried = 0; ; tried += 1) {
				const end = text.indexOf(token.close, search);
				if (end < 0)
					return fail(
						`${where} (an atom's element) does not close after offset ${start} of a text of length ${text.length}`,
					);
				if (tried === PI_RICH_TEXT_MAX_PASTE_CLOSERS) {
					bound = `more than ${PI_RICH_TEXT_MAX_PASTE_CLOSERS} closing candidates for a paste`;
					return false;
				}
				if (read(index + 1, end + token.close.length)) return true;
				// Over a bound the row has no plan, even if a later reading would match.
				if (bound) return false;
				search = end + 1;
			}
		}
		if (options.prefix || position === text.length) return true;
		return fail(
			`the text continues past its last part at offset ${position} of length ${text.length}`,
		);
	};
	if (read(0, 0)) return undefined;
	return bound ? `matching exceeds its bound (${bound})` : failure;
}

/** The first Oh My Pi version that builds user rows from `richText`. */
export const PI_OMP_RICH_TEXT_SINCE = [19, 4, 2] as const;

/**
 * Why a tail cannot be encoded because of a rich row, or undefined. `harmony`
 * models escape tokens across the whole text, which a gap could split.
 */
export function piRichTextTailRefusal(
	tail: readonly unknown[],
	harmony: boolean,
	ompHostVersion?: string,
): string | undefined {
	if (ompVersionBefore(ompHostVersion, PI_OMP_RICH_TEXT_SINCE))
		return undefined;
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
