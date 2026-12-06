import { isRecord } from "@magic-context/core/shared/record-type-guard";

export const MAX_TEXT_UNITS = 32 * 1024 * 1024;

export type PiResponsesTextPhase =
	| "commentary"
	| "final_answer"
	| "partial_answer";

export function isPiResponsesTextPhase(
	value: unknown,
): value is PiResponsesTextPhase {
	return (
		value === "commentary" ||
		value === "final_answer" ||
		value === "partial_answer"
	);
}

/** Oh My Pi decodes one Responses message item into one block, joining its text parts without separators. */
export function concatenateOutputText(
	parts: readonly unknown[],
): string | undefined {
	const texts: string[] = [];
	let units = 0;
	for (const part of parts) {
		if (
			!isRecord(part) ||
			part.type !== "output_text" ||
			typeof part.text !== "string"
		)
			return undefined;
		units += part.text.length;
		if (units > MAX_TEXT_UNITS) return undefined;
		texts.push(part.text);
	}
	return texts.join("");
}

const DROP_PLACEHOLDER = /^\[dropped §\d+§\]$/u;

/** The exact text a dropped part is sent as: `[dropped §N§]` and nothing else. */
export function isPiDropPlaceholder(text: string): boolean {
	return DROP_PLACEHOLDER.test(text);
}
