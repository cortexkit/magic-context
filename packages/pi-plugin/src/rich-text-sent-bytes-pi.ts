import { createHash } from "node:crypto";
import { asRecord } from "./rich-text-parts-pi";

/*
 * The record of the bytes each rich-text user row was sent with.
 *
 * Signed thinking on a prefix-bound model is valid only behind the bytes it
 * was produced behind, and what Oh My Pi sends for a user row is a function
 * of what the plugin hands it: the row's plain copy and attachments
 * (`content`, images included), its whole rich copy (`richText`, every
 * element with every field, so an image's size or path counts), and whether
 * it is a steered message. A digest of those, per row, is enough to tell
 * whether a later request sends the same bytes for that row on one host
 * version. Rows are keyed by their timestamp and their place among the rich
 * rows sharing it: no stage writes a user message's timestamp, and the key
 * stays the same when the host gives the newest row its entry id one pass
 * after it was first sent. Two rows that trade places under one timestamp
 * compare as changed, which only releases more.
 */

export interface PiRichTextRowBytes {
	key: string;
	digest: string;
	/** Sent exactly as the host made the row (for the first pass of a process). */
	hostForm: boolean;
}

/** The digest of one row as it is handed to the host. */
export function piRichTextRowDigest(message: unknown): string {
	const source = asRecord(message) ?? {};
	return createHash("sha256")
		.update(
			JSON.stringify([
				source.content ?? null,
				source.richText ?? null,
				source.steering === true,
			]),
		)
		.digest("base64url");
}

/** The record key of each row at `indices` (see the header). */
export function piRichTextRowBytesKeys(
	messages: readonly unknown[],
	indices: readonly number[],
): string[] {
	const seen = new Map<string, number>();
	return indices.map((index) => {
		const stamp = String(asRecord(messages[index])?.timestamp ?? "");
		const count = seen.get(stamp) ?? 0;
		seen.set(stamp, count + 1);
		return `${stamp}:${count}`;
	});
}
