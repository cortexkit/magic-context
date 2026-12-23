import { ompVersionBefore } from "./pi-harness-kind";

/*
 * Oh My Pi's folding of messages behind a tool result.
 *
 * Gemini 4 often answers a user message that directly follows a tool result
 * with nothing, so for those models the host puts the message inside the
 * result instead of sending it as a row of its own (@oh-my-pi/pi-ai
 * src/providers/transform-messages.ts, foldUserMessagesIntoToolResults:
 * 19.1.0 :1632, 19.8.10 :1897; not in 19.0.1). It is the last step of
 * transformMessages, after tool results were moved to their calls and stand-ins
 * were written for missing ones, so it works on the history as projected here:
 *
 * - Every user or developer message directly behind a tool result is folded,
 *   and so is each further one behind it. What the host turns into such a
 *   message (notices, messages from another agent, file mentions, shell
 *   commands, summaries, notes on stale results) folds the same way.
 * - Of several results in a row, the last one takes the messages.
 * - The message's blocks are appended to the result's blocks, images included.
 *   A string becomes one text block, or none when it is blank; a blank text
 *   block of a list is kept.
 * - A message that carries native provider history keeps its row. From 19.7.0
 *   so does a developer message that only announces tools.
 *
 * No separator is added here. The Chat Completions and Responses converters
 * join the text blocks of a result with a line break.
 */

/** The fields of the receiving model that decide whether its messages are folded. */
interface PiFoldingModel {
	api?: string;
	compat?: unknown;
	compatConfig?: unknown;
	identity?: unknown;
}

function object(value: unknown): Record<string, unknown> | undefined {
	return value && typeof value === "object" && !Array.isArray(value)
		? (value as Record<string, unknown>)
		: undefined;
}

// Providers for which the host's model catalogue writes no `compat` record, or
// did not in 19.1.0 (google-interactions has one since 19.7.0). Their converters read the switch from the model itself, so without
// the record nothing is folded.
const APIS_WITHOUT_COMPAT = new Set([
	"kiro-api",
	"cursor-agent",
	"gitlab-duo-agent",
	"google-gemini-cli",
	"google-interactions",
	"factory-droid-agent",
	"apple-foundation-models",
	"antigravity-acp",
]);

/**
 * Whether the host folds messages into the tool result in front of them for
 * this model: "always", "never", or "possible" when the model does not say.
 *
 * The host stores the answer on the model it hands to extensions, as
 * `compat.foldUserAfterToolResult`, and its converters read it from that same
 * object. The model catalogue writes it only for the Chat Completions,
 * Responses, Azure Responses, Codex and OpenRouter APIs; the `compat` record
 * of any other API has no such field, and nothing is folded there.
 *
 * `compat` is missing on a model with an API name of an extension's own. When
 * that extension passes the request on to the host's Chat Completions
 * streamer, the host fills the record in for that one request
 * (openai-completions.ts resolveOpenAICompletionsCompat, 19.8.10 :2146) from
 * the user's setting (`compatConfig`) or, without one, from the catalogue's
 * rule: every model of class "gemini" and revision 4
 * (compat/rules/classes/gemini.kdl). An extension with its own converter does
 * not fold. The model cannot tell the two apart, only the request can, so the
 * answer is "possible" and the request check accepts either form.
 */
export function piOmpFoldsUserMessages(
	model: PiFoldingModel | undefined,
	ompHostVersion?: string,
): "always" | "never" | "possible" {
	if (!model?.api || ompVersionBefore(ompHostVersion, [19, 1, 0]))
		return "never";
	if (model.compat !== undefined)
		return object(model.compat)?.foldUserAfterToolResult ? "always" : "never";
	if (APIS_WITHOUT_COMPAT.has(model.api)) return "never";
	const identity = object(model.identity);
	const gemini4 =
		identity?.class === "gemini" &&
		/^4(?:\.|$)/.test(String(identity.revision));
	return (object(model.compatConfig)?.foldUserAfterToolResult ?? gemini4)
		? "possible"
		: "never";
}

const FOLDED = Symbol("messages folded into this tool result");

/** What the host folded into a prepared tool result. */
export interface PiFoldedMessages {
	/** The tool result as it was before. */
	result: Record<string, unknown>;
	messages: readonly Record<string, unknown>[];
}

export function piFoldedMessages(value: unknown): PiFoldedMessages | undefined {
	const message = object(value);
	return message && FOLDED in message
		? (Reflect.get(message, FOLDED) as PiFoldedMessages)
		: undefined;
}

function keepsItsRow(
	message: Record<string, unknown>,
	ompHostVersion: string | undefined,
): boolean {
	// Not a message kind that becomes a user or developer message, or, for a
	// file mention left as it is, one whose rows are not modelled for this API.
	if (
		message.role === "assistant" ||
		message.role === "toolResult" ||
		message.role === "system" ||
		message.role === "fileMention"
	)
		return true;
	// The plugin removes a stored Responses history from user messages and
	// summaries it returns (preparePiDispatch), so the host does not see that one.
	const payload = message.providerPayload;
	if (
		payload &&
		(message.role === "developer" ||
			object(payload)?.type !== "openaiResponsesHistory")
	)
		return true;
	return (
		message.role === "developer" &&
		!!message.additionalTools &&
		!ompVersionBefore(ompHostVersion, [19, 7, 0])
	);
}

function foldedBlocks(message: Record<string, unknown>): readonly unknown[] {
	const { content } = message;
	if (typeof content === "string")
		return content.trim() ? [{ type: "text", text: content }] : [];
	if (Array.isArray(content)) return content;
	// A shell or Python execution or a branch summary: the host writes its text
	// from other fields. Only the kinds of blocks are needed from this list; the
	// text is checked against the message itself.
	return [
		{ type: "text", text: "Text written by the host" },
		...(Array.isArray(message.images) ? message.images : []),
	];
}

/**
 * The prepared messages with each foldable message inside the tool result in
 * front of it, as the host sends them to a model that needs it. The input is
 * not changed.
 */
export function piOmpFoldedHistory(
	messages: readonly unknown[],
	ompHostVersion?: string,
): unknown[] {
	const history: unknown[] = [];
	for (const value of messages) {
		const message = object(value);
		const previous = object(history.at(-1));
		if (
			!message ||
			previous?.role !== "toolResult" ||
			!Array.isArray(previous.content) ||
			keepsItsRow(message, ompHostVersion)
		) {
			history.push(value);
			continue;
		}
		const before = piFoldedMessages(previous);
		history[history.length - 1] = {
			...previous,
			content: [...previous.content, ...foldedBlocks(message)],
			[FOLDED]: {
				result: before?.result ?? previous,
				messages: [...(before?.messages ?? []), message],
			} satisfies PiFoldedMessages,
		};
	}
	return history;
}
