/*
 * What Oh My Pi 19.4.2 and later does with the `richText` field of a user
 * message, read from pi-wire src/rich-text.ts and pi-coding-agent
 * src/atoms/format.ts and src/session/messages.ts (identical in 19.4.2, 19.4.3
 * and 19.4.4). Shared by the settle step (rich-text-rows-pi.ts) and the request
 * check's model of a continued request (pi-dispatch-rich-text-row.ts).
 */

type RichNode = Record<string, unknown>;
export type PiRichTextPart = string | RichNode;

export function asRecord(value: unknown): Record<string, unknown> | undefined {
	return value && typeof value === "object" && !Array.isArray(value)
		? (value as Record<string, unknown>)
		: undefined;
}

/**
 * The host's flattenRichText: nested lists are walked in order, neighbouring
 * strings are joined and empty strings are dropped; any other value is a node.
 */
export function flattenPiRichText(input: unknown): PiRichTextPart[] {
	const parts: PiRichTextPart[] = [];
	const append = (value: unknown): void => {
		if (Array.isArray(value)) {
			for (const part of value) append(part);
		} else if (typeof value !== "string") {
			parts.push(value as RichNode);
		} else if (value) {
			const last = parts[parts.length - 1];
			if (typeof last === "string") parts[parts.length - 1] = last + value;
			else parts.push(value);
		}
	};
	append(input);
	return parts;
}

/**
 * The model text of a plain part, which equals its plain copy (`atomPlainCopy`
 * and the md branch of richTextToLlmText); undefined for a rendered atom.
 * convertOne passes only the obfuscator to richTextToLlmText, so a model
 * mention without an agent is its plain copy too.
 */
export function piPlainRichTextPartText(
	part: PiRichTextPart,
): string | undefined {
	if (typeof part === "string") return part;
	const node = asRecord(part);
	switch (node?.type) {
		case "md":
			return typeof node.data === "string" ? node.data : undefined;
		case "mention":
			return typeof node.url === "string" ? node.url : undefined;
		case "skill":
			return typeof node.name === "string" ? `/skill:${node.name}` : undefined;
		case "model":
			if (node.agent) return undefined;
			if (!node.selector) return "";
			return typeof node.selector === "string"
				? `^${node.selector}`
				: undefined;
		default:
			return undefined;
	}
}

/** The host builds the row from `richText` exactly when the field is truthy. */
export function piUserRowFromRichText(message: unknown): boolean {
	const source = asRecord(message);
	return source?.role === "user" && !!source.richText;
}

/** A user message whose row the host builds from a list holding a rendered atom. */
export function piRichTextRendersAtom(message: unknown): boolean {
	if (!piUserRowFromRichText(message)) return false;
	return flattenPiRichText(asRecord(message)?.richText).some(
		(part) => piPlainRichTextPartText(part) === undefined,
	);
}

/**
 * The host's model text for a list of plain parts (each part's text joined in
 * order); undefined when the list holds a rendered atom.
 */
export function piPlainRichTextRendering(
	richText: unknown,
): string | undefined {
	let text = "";
	for (const part of flattenPiRichText(richText)) {
		const plain = piPlainRichTextPartText(part);
		if (plain === undefined) return undefined;
		text += plain;
	}
	return text;
}

// Plain lists whose message's `content`, as the host handed it over, was not
// the list's rendering. Recorded by the settle step's snapshot at the start of
// a pass (keyed by the list itself, which the plugin never edits and its copies
// of a message keep), so every later stage treats them like a list with a
// rendered atom.
const keptPlainLists = new WeakSet<object>();

export function markPiRichTextListKept(richText: unknown): void {
	if (richText && typeof richText === "object") keptPlainLists.add(richText);
}

/**
 * A user message whose list the settle step keeps and edits instead of
 * deleting: it holds a rendered atom, or its `content` was not the list's
 * rendering. Edits inside the text of such a message are not made.
 */
export function piRichTextKeepsList(message: unknown): boolean {
	if (piRichTextRendersAtom(message)) return true;
	if (!piUserRowFromRichText(message)) return false;
	const richText = asRecord(message)?.richText;
	return (
		!!richText && typeof richText === "object" && keptPlainLists.has(richText)
	);
}
