import { isRecord } from "@magic-context/core/shared/record-type-guard";

export const MAX_TEXT_UNITS = 32 * 1024 * 1024;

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
