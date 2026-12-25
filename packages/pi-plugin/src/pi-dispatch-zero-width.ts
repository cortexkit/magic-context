/*
 * The zero-width spaces (U+200B) Oh My Pi puts into a request after the
 * context hook. A model behind a gateway can write its reasoning or a tool call
 * as plain text, and the host reads such text by its tags. So that a file or a
 * message that quotes a tag is not read that way when the model repeats it, the
 * host breaks the tag: `<think>` is sent with a zero-width space behind the
 * `<` (@oh-my-pi/pi-ai src/utils/tool-markup-defuse.ts, from 19.8.2). Which
 * tags it breaks depends on the model, the endpoint, the tools and the version.
 *
 * What it does to them does not: from 19.8.2 to 19.8.14 it only ever adds these
 * spaces, each directly behind a visible character, and changes nothing else.
 * So the request check needs none of the host's lists. It leaves such spaces
 * out of the prepared messages and out of its own copy of the request, and
 * compares everything else as before. A character that shows nothing cannot
 * bring removed text back, and any other addition is still a difference.
 *
 * A space behind white space or at the start of a text is not the host's and
 * stays. A message can consist of nothing but one, and left out it would be an
 * empty message, which providers do not send.
 */

const SPACE = "\u200b";
const BEHIND_VISIBLE = /([^\s\u200b])\u200b+/g;
const MAX_DEPTH = 128;
const JSON_STRING = /"(?:[^"\\]|\\.)*"/g;

/** Whether `text` may hold such a space, as itself or as JSON spells it. */
function mayHoldSpace(text: string): boolean {
	return text.includes(SPACE) || text.includes("\\u200");
}

/**
 * Whether anything in `value` may hold such a space. Nearly every request holds
 * none, and this look is all it then costs, so it builds nothing.
 */
function anyMayHoldSpace(
	value: unknown,
	depth: number,
	skip?: string,
): boolean {
	if (typeof value === "string") return mayHoldSpace(value);
	if (!value || typeof value !== "object" || depth > MAX_DEPTH) return false;
	if (Array.isArray(value)) {
		for (const item of value)
			if (anyMayHoldSpace(item, depth + 1, skip)) return true;
		return false;
	}
	if (ArrayBuffer.isView(value)) return false;
	const source = value as Record<PropertyKey, unknown>;
	for (const key in source)
		if (
			key !== skip &&
			(mayHoldSpace(key) || anyMayHoldSpace(source[key], depth + 1, skip))
		)
			return true;
	// Symbols carry what the plugin itself notes on a prepared message.
	for (const key of Object.getOwnPropertySymbols(source))
		if (anyMayHoldSpace(source[key], depth + 1, skip)) return true;
	return false;
}

function isJson(text: string): boolean {
	if (!/^\s*[[{]/.test(text)) return false;
	try {
		JSON.parse(text);
		return true;
	} catch {
		return false;
	}
}

/**
 * One text without the spaces the host adds. In JSON written as text, such as
 * tool-call arguments, each string is read by its value, so that a line break
 * in front of a space counts as one and the spelling `\u200b` is found too.
 */
function withoutMarkupSpaces(text: string): string {
	if (!mayHoldSpace(text)) return text;
	if (!isJson(text)) return text.replace(BEHIND_VISIBLE, "$1");
	return text.replace(JSON_STRING, (literal) => {
		if (!mayHoldSpace(literal)) return literal;
		const value: string = JSON.parse(literal);
		const plain = value.replace(BEHIND_VISIBLE, "$1");
		return plain === value ? literal : JSON.stringify(plain);
	});
}

/** One text without any zero-width space, to recognise it wherever they stand. */
export function piWithoutZeroWidth(text: string): string {
	return text.includes(SPACE) ? text.replaceAll(SPACE, "") : text;
}

/** `change` on every string in `value`, keys included; `value` itself when nothing changed. */
function mapStrings(
	value: unknown,
	change: (text: string) => string,
	depth = 0,
): unknown {
	if (typeof value === "string") return change(value);
	if (!value || typeof value !== "object" || depth > MAX_DEPTH) return value;
	if (Array.isArray(value)) {
		let output: unknown[] | undefined;
		for (const [index, item] of value.entries()) {
			const mapped = mapStrings(item, change, depth + 1);
			if (mapped === item) continue;
			output ??= value.slice();
			output[index] = mapped;
		}
		return output ?? value;
	}
	const prototype = Object.getPrototypeOf(value);
	// Bytes, abort signals and other objects of a class hold no text to read.
	if (prototype !== Object.prototype && prototype !== null) return value;
	const source = value as Record<PropertyKey, unknown>;
	let output: Record<PropertyKey, unknown> | undefined;
	let renamed = false;
	for (const key of Reflect.ownKeys(source)) {
		const mapped = mapStrings(source[key], change, depth + 1);
		if (typeof key === "string" && change(key) !== key) renamed = true;
		if (mapped === source[key]) continue;
		output ??= { ...source };
		output[key] = mapped;
	}
	if (!renamed) return output ?? value;
	const from = output ?? source;
	return Object.fromEntries(
		Reflect.ownKeys(from).map((key) => [
			typeof key === "string" ? change(key) : key,
			from[key],
		]),
	);
}

/**
 * `value`, a prepared message, a request or a part of one, as the check reads
 * it: every text and key without the spaces the host adds. Returns `value`
 * itself when it holds none, and never changes it. `unread` names a field that
 * nobody compares: it is not searched for such spaces.
 */
export function piWithoutMarkupSpaces<T>(value: T, unread?: string): T {
	try {
		return anyMayHoldSpace(value, 0, unread)
			? (mapStrings(value, withoutMarkupSpaces) as T)
			: value;
	} catch {
		// Whatever cannot be read here is refused by the check that needs it.
		return value;
	}
}

/** The same without any zero-width space at all; see piWithoutZeroWidth. */
export function piWithoutAnyZeroWidth<T>(value: T): T {
	return mapStrings(value, piWithoutZeroWidth) as T;
}
