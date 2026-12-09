import type { Message } from "./kept-call-fixture";

/*
 * The host's view of messages for tests of Oh My Pi rich-text user rows: the
 * rows Oh My Pi 19.4.2 to 19.4.4 builds for the model from a user message,
 * from `richText` when the field is truthy and from `content` otherwise, with
 * the steering envelope around a steered message. Each atom is rendered as
 * the host's `richTextToLlmText` renders it without a secret obfuscator
 * (pi-coding-agent src/atoms/format.ts, formatWireXmlTag in
 * src/atoms/wire-reference.ts), and a message is converted as
 * `wrapSteeringForModel` and `convertToLlm` convert it (src/session/messages.ts).
 * The Oh My Pi host lane runs the installed formatter and conversion over the
 * full table of atom kinds and fails when this view differs from them
 * (packages/e2e-tests/tests/omp-rich-text-rows.test.ts).
 */

export type RichMessage = Message & { richText?: unknown };

/** The host's flattenRichText: nested lists in order, strings joined, empty strings dropped. */
export function flatRichText(rich: unknown): unknown[] {
	const parts: unknown[] = [];
	const append = (value: unknown): void => {
		if (Array.isArray(value)) {
			for (const part of value) append(part);
		} else if (typeof value !== "string") {
			parts.push(value);
		} else if (value) {
			const last = parts.at(-1);
			if (typeof last === "string") parts[parts.length - 1] = last + value;
			else parts.push(value);
		}
	};
	append(rich);
	return parts;
}

// pi-utils escapeXmlAttribute: `&`, `<`, `>` and `"`.
const escapeAttribute = (value: string): string =>
	value
		.replace(/&/g, "&amp;")
		.replace(/</g, "&lt;")
		.replace(/>/g, "&gt;")
		.replace(/"/g, "&quot;");

function xmlTag(
	tag: string,
	attrs: Record<string, string | undefined>,
	body?: string,
): string {
	let head = `<${tag}`;
	for (const [key, value] of Object.entries(attrs)) {
		if (value === undefined) continue;
		head += ` ${key}="${escapeAttribute(value.replace(/[\r\n]+/g, " "))}"`;
	}
	return body === undefined ? `${head}/>` : `${head}>\n${body}\n</${tag}>`;
}

type Node = Record<string, unknown>;

function plainCopy(node: Node): string {
	switch (node.type) {
		case "secret":
			return node.ephemeral || !node.id ? "" : `@s:${String(node.id)}`;
		case "image":
		case "video":
			return "";
		case "paste":
			return flatRichText(node.content)
				.map((part) =>
					typeof part === "string"
						? part
						: (part as Node)?.type === "md"
							? String((part as Node).data)
							: plainCopy(part as Node),
				)
				.join("");
		case "model":
			return node.selector ? `^${String(node.selector)}` : "";
		case "skill":
			return `/skill:${String(node.name)}`;
		case "mention":
			return String(node.url);
		default:
			// The host's switch has no branch for an unknown kind, so its
			// plain copy is the text of `undefined`.
			return "undefined";
	}
}

const mediaAttrs = (node: Node) => {
	const dims = node.dims as { w?: unknown; h?: unknown } | undefined;
	return {
		id: String(node.ref ?? node.n),
		size: dims ? `${String(dims.w)}x${String(dims.h)}` : undefined,
		path: typeof node.link === "string" ? node.link : undefined,
	};
};

/** The host's richTextToLlmText, without a secret obfuscator. */
export function hostRichText(rich: unknown): string {
	let text = "";
	for (const part of flatRichText(rich)) {
		if (typeof part === "string") {
			text += part;
			continue;
		}
		const node = (part ?? {}) as Node;
		switch (node.type) {
			case "md":
				text += String(node.data);
				break;
			case "secret":
				// A named secret without an obfuscator is its plain copy; a
				// reference-only secret is sent only when an obfuscator knows it.
				if (node.id) text += plainCopy(node);
				break;
			case "image":
				text += xmlTag("IMG", mediaAttrs(node));
				break;
			case "video":
				text += xmlTag("VID", mediaAttrs(node));
				break;
			case "paste": {
				const body = hostRichText(node.content);
				text += node.wrapped
					? xmlTag("ATT", { id: String(node.ref ?? node.n) }, body)
					: body;
				break;
			}
			case "model": {
				const agent = typeof node.agent === "string" ? node.agent : undefined;
				const number = agent ? /^m([1-9][0-9]*)$/.exec(agent)?.[1] : undefined;
				text += agent
					? xmlTag("MDL", {
							id: number,
							agent,
							name: typeof node.name === "string" ? node.name : undefined,
						})
					: plainCopy(node);
				break;
			}
			default:
				text += plainCopy(node);
		}
	}
	return text;
}

/** pi-coding-agent prompts/steering/user-interjection.md, rendered. */
export const STEERING_NOTICE =
	"<system-notice>\nUser interjection during work: priority; supersedes conflicting prior instructions. Re-read; ensure current work reflects user intent.\n</system-notice>\n";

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

const imagesOf = (message: Message): unknown[] =>
	Array.isArray(message.content)
		? (message.content as { type?: string }[]).filter(
				(part) => part?.type === "image",
			)
		: [];

/** One user message as the host converts it for the model. */
export function hostUserMessage(message: RichMessage): Message {
	if (message.role !== "user") return message;
	const steered = message.steering === true;
	if (message.richText) {
		const { richText, steering: _steering, ...rest } = message;
		const projected = hostRichText(richText);
		const text =
			steered && projected ? `${STEERING_NOTICE}${projected}` : projected;
		return {
			...rest,
			content:
				typeof rest.content === "string"
					? text
					: [{ type: "text", text }, ...imagesOf(message)],
		};
	}
	if (!steered) return message;
	const { steering: _steering, ...rest } = message;
	if (typeof message.content === "string")
		return message.content.length === 0
			? message
			: { ...rest, content: `${STEERING_NOTICE}${message.content}` };
	const text = contentText(message);
	if (text.length === 0) return message;
	return {
		...rest,
		content: [
			{ type: "text", text: `${STEERING_NOTICE}${text}` },
			...imagesOf(message),
		],
	};
}

/** The text the host sends for a user row (its text parts joined). */
export function hostText(message: RichMessage): string {
	return contentText(hostUserMessage(message));
}

/** The messages as the host serialises them: user rows as the host builds them. */
export function hostView(messages: readonly RichMessage[]): Message[] {
	return messages.map(hostUserMessage);
}
