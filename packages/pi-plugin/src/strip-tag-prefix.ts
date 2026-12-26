/**
 * Strip injected `§N§` tag prefixes AND defensively strip cargo-cult MC tag
 * notation from assistant text before Pi persists the message.
 *
 * Mirrors OpenCode's `text-complete.ts` via {@link stripPersistedAssistantText}:
 * whole `§N§` pairs globally, malformed hybrids, then stray `§`. Does not strip
 * bare leading digits on the transform path.
 *
 * Pi persists raw assistant text from `message_end`; this hook mutates text parts
 * before `agent-session.ts:appendMessage()` writes jsonl.
 *
 * Only `assistant` messages are stripped. User/tool messages keep intentional tags.
 */

import { stripPersistedAssistantText } from "@magic-context/core/hooks/magic-context/tag-content-primitives";
import {
	isTextAsWritten,
	noteWrittenText,
} from "@magic-context/core/hooks/magic-context/unnumbered-replies";

type FinishedReply = {
	role?: unknown;
	content?: unknown;
	timestamp?: unknown;
};

/**
 * Note the texts of a finished reply as the model wrote them, before the strips
 * below change them: the saved reply no longer shows whether a text had a
 * number. A reply has no entry id yet, so its start time names it; the host
 * keeps that time in the saved entry and in every request.
 *
 * Never throws: it runs in front of the strip that the saved reply needs.
 */
export function notePiWrittenReply(ctx: unknown, message: unknown): void {
	try {
		const reply = message as FinishedReply | null | undefined;
		if (reply?.role !== "assistant" || typeof reply.timestamp !== "number")
			return;
		if (!Array.isArray(reply.content)) return;
		const sessionId = (
			ctx as { sessionManager: { getSessionId(): unknown } }
		).sessionManager.getSessionId();
		if (typeof sessionId !== "string" || sessionId.length === 0) return;
		let position = 0;
		for (const part of reply.content) {
			if (part?.type !== "text") continue;
			if (typeof part.text === "string")
				noteWrittenText(
					sessionId,
					String(reply.timestamp),
					String(position),
					part.text,
				);
			position++;
		}
	} catch {
		// Without a note the text gets its number, as before.
	}
}

/** Whether the model wrote this text of the reply exactly so, without a number. */
export function isPiTextAsWritten(
	sessionId: string,
	message: unknown,
	textPosition: number,
	text: string,
): boolean {
	const startedAt = (message as FinishedReply | null | undefined)?.timestamp;
	return (
		typeof startedAt === "number" &&
		isTextAsWritten(sessionId, String(startedAt), String(textPosition), text)
	);
}

/**
 * Mutate the given assistant message's text parts in place to strip MC tag notation.
 *
 * Returns true if any text was modified. Production callers use `registerStripTagPrefix`.
 */

export function stripTagPrefixFromAssistantMessage(message: {
	role: string;
	provider?: string;

	content: unknown;
}): boolean {
	if (message.role !== "assistant") return false;

	if (!Array.isArray(message.content)) return false;

	let mutated = false;

	for (const part of message.content) {
		if (
			part === null ||
			typeof part !== "object" ||
			(part as { type?: unknown }).type !== "text"
		) {
			continue;
		}

		const textPart = part as { type: "text"; text: unknown };

		if (typeof textPart.text !== "string") continue;

		const stripped = stripPersistedAssistantText(
			textPart.text,
			message.provider === "anthropic",
		);

		if (stripped !== textPart.text) {
			textPart.text = stripped;

			mutated = true;
		}
	}

	return mutated;
}

/**
 * The text Oh My Pi's `assistant_message` hook (registered below) leaves in one
 * text part of a finished reply: the same rule as
 * {@link stripTagPrefixFromAssistantMessage}. The request check reads a text
 * block that lost its signature to this hook through this same function
 * (`matchLiftedMessage`), so the two cannot drift apart.
 *
 * A text part with no `§` in it is left exactly as the model wrote it. The
 * shared cleanup also trims surrounding whitespace, and Oh My Pi treats any
 * byte change as a rewrite: it drops the part's `textSignature` (the binding
 * of the text to its native OpenAI Responses item and phase) and, from 18.19.0,
 * copies the trimmed text into the stored native item. A whitespace-only trim
 * removes no tag notation, so it is not worth losing that binding.
 */
export function ompHookCleanedText(text: string, provider: string): string {
	if (!text.includes("§")) return text;
	return stripPersistedAssistantText(text, provider === "anthropic");
}

/**
 * Content for an Oh My Pi `assistant_message` result: a copy of `content` with
 * each text part cleaned by {@link ompHookCleanedText}, or undefined when
 * nothing changes. Parts stay in their positions and keep every other field,
 * because Oh My Pi rejects a replacement that changes anything except text.
 */
export function strippedAssistantContent(
	content: unknown,
	provider = "anthropic",
): unknown[] | undefined {
	if (!Array.isArray(content)) return undefined;
	let copy: unknown[] | undefined;
	for (let index = 0; index < content.length; index++) {
		const part = content[index] as { type?: unknown; text?: unknown } | null;
		if (part === null || typeof part !== "object" || part.type !== "text") {
			continue;
		}
		if (typeof part.text !== "string") continue;
		const stripped = ompHookCleanedText(part.text, provider);
		if (stripped === part.text) continue;
		copy ??= content.slice();
		copy[index] = { ...part, text: stripped };
	}
	return copy;
}

/** The one Oh My Pi extension call this module needs; stock Pi's types lack the event. */
type AssistantMessageHookApi = {
	on(
		event: "assistant_message",
		handler: (
			event: unknown,
			ctx: unknown,
		) => { content: unknown[] } | undefined,
	): unknown;
};

/**
 * Strip the tag prefix from the reply Oh My Pi saves.
 *
 * Oh My Pi hands `message_end` handlers a detached copy of the message
 * (`cloneMessageNotification`), so the in-place `message_end` strip changes
 * nothing there. Its supported hook for editing a finished assistant message
 * is `assistant_message`: it runs before the message reaches agent context,
 * `message_end` listeners and session persistence, and takes replacement
 * `content` whose text parts may differ only in `text`. Stock Pi has no such
 * event and keeps using the `message_end` strip.
 */
export function registerOmpAssistantMessageStrip(
	pi: unknown,
	isActive: () => boolean,
): void {
	const api = pi as AssistantMessageHookApi;
	api.on("assistant_message", (event, ctx) => {
		try {
			if (!isActive()) return undefined;
			const message = (event as { message?: unknown } | null)?.message as
				| { role?: unknown; content?: unknown; provider?: string }
				| undefined;
			if (message?.role !== "assistant") return undefined;
			// message_end shows the reply only after this hook's changes.
			notePiWrittenReply(ctx, message);
			const content = strippedAssistantContent(
				message.content,
				message.provider ?? "unknown",
			);
			return content === undefined ? undefined : { content };
		} catch {
			return undefined;
		}
	});
}
