import type { Message } from "./kept-call-fixture";

/*
 * The host's view of messages for tests of Oh My Pi rich-text user rows: the
 * host builds a user row from `richText` when it is present (each atom
 * rendered as the host renders it for the model) and from `content`
 * otherwise. Atom renderings follow the host's own forms closely enough for a
 * full request, where the request check does not compare user text.
 */

export type RichMessage = Message & { richText?: unknown };

export function flatRichText(rich: unknown): unknown[] {
	if (typeof rich === "string") return [rich];
	if (!Array.isArray(rich)) return [];
	return rich.flatMap((part) =>
		Array.isArray(part) ? flatRichText(part) : [part],
	);
}

function partText(part: unknown): string {
	if (typeof part === "string") return part;
	const node = part as Record<string, unknown>;
	switch (node?.type) {
		case "mention":
			return String(node.url);
		case "image":
			return `<IMG id="${String(node.ref)}"/>`;
		case "paste":
			return `<ATT id="${String(node.ref)}">\n${String(node.content)}\n</ATT>`;
		default:
			return `<${String(node?.type)}/>`;
	}
}

export function contentTexts(message: Message): string[] {
	const content = message.content;
	if (typeof content === "string") return [content];
	if (!Array.isArray(content)) return [];
	return content.flatMap((part) => {
		const block = part as { type?: string; text?: unknown };
		return block?.type === "text" && typeof block.text === "string"
			? [block.text]
			: [];
	});
}

export const contentText = (message: Message): string =>
	contentTexts(message).join("\n");

/** The text the host sends for a user row. */
export function hostText(message: RichMessage): string {
	return message.richText
		? flatRichText(message.richText).map(partText).join("")
		: contentText(message);
}

/** The messages as the host serialises them: user rows from their rich text. */
export function hostView(messages: readonly RichMessage[]): Message[] {
	return messages.map((message) => {
		if (message.role !== "user" || !message.richText) return message;
		const { richText: _richText, ...rest } = message;
		const images = Array.isArray(message.content)
			? (message.content as { type?: string }[]).filter(
					(part) => part?.type === "image",
				)
			: [];
		return {
			...rest,
			content: [{ type: "text", text: hostText(message) }, ...images],
		};
	});
}
