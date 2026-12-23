import {
	piAgentHistory,
	piIsDeveloperHistory,
	piOmpExcludedCustom,
	piOmpIncomingAgentMessage,
} from "./pi-dispatch-agent-history";
import { piOmitsTruncatedAssistant } from "./pi-dispatch-assistant-history";
import type { PiChatHistoryModel } from "./pi-dispatch-chat-history";
import {
	piOmpFoldedHistory,
	piOmpFoldsUserMessages,
} from "./pi-dispatch-omp-fold";
import { piOmpUserCustomRow, piOmpUserHistory } from "./pi-dispatch-omp-user";
import { piResponsesReplayedCalls } from "./pi-dispatch-responses-replay";
import {
	PI_OMP_RICH_TEXT_SINCE,
	PiRichTextRowText,
	piRichTextRowPattern,
} from "./pi-dispatch-rich-text-row";
import { piToolCallWireId } from "./pi-dispatch-tool-ids";
import { ompVersionBefore } from "./pi-harness-kind";
import { piUserRowFromRichText } from "./rich-text-parts-pi";

function object(value: unknown): Record<string, unknown> | undefined {
	return value && typeof value === "object" && !Array.isArray(value)
		? (value as Record<string, unknown>)
		: undefined;
}

/** A text block's content: a string, or the parts of a text built from rich text. */
type TailText = string | PiRichTextRowText;

const isTailText = (value: unknown): value is TailText =>
	typeof value === "string" || value instanceof PiRichTextRowText;

/** The text with `change` applied to each string that is known exactly. */
function mapText(value: TailText, change: (text: string) => string): TailText {
	if (typeof value === "string") return change(value);
	return new PiRichTextRowText(
		value.tokens.map((token) =>
			"exact" in token
				? { exact: change(token.exact) }
				: "close" in token
					? { open: change(token.open), close: change(token.close) }
					: { ...token, open: change(token.open) },
		),
	);
}

/** The texts one behind the other, a line break between two. */
function joinText(texts: readonly TailText[]): TailText {
	if (texts.every((value) => typeof value === "string"))
		return texts.join("\n");
	const tokens = texts.flatMap((value, index) => [
		...(index ? [{ exact: "\n" }] : []),
		...(typeof value === "string" ? [{ exact: value }] : value.tokens),
	]);
	return new PiRichTextRowText(tokens);
}

const OMITTED_IMAGE = "[image omitted: model does not support vision]";
// The output Oh My Pi gives a call left without one (repairOrphanResponsesToolCalls,
// openai-shared.ts:1701-1702 in 18.19.0 and 18.20.0, :1704-1705 in 18.20.3).
const ORPHAN_TOOL_CALL_PLACEHOLDER =
	"[No tool output recorded: the tool call was interrupted before it produced a result.]";

/**
 * The items Oh My Pi puts between the response it continues and the tail when
 * it replays that response's stored items with other calls than the message
 * has (a reused call id; see pi-dispatch-responses-replay): a placeholder output
 * for the last stored call when no output of the tail answers it, then each
 * call the stored items lack, encoded as convertResponsesAssistantMessage
 * encodes it. Empty when the replay sends the message's own calls; undefined
 * when OMP could not continue the response (a placeholder would land inside
 * it) or the appended calls cannot be encoded here.
 *
 * `outputs` are the wire ids of the tail's tool outputs, renamed the way
 * transformMessages renames them. Same in pi-ai 18.19.0, 18.20.0 and 18.20.3:
 * openai-shared.ts:2405-2429 (18.20.3 :2452-2476) appends the calls,
 * :2788-2795 (:2841-2848) encodes them, :1718-1761 (:1721-1764) repairs, and
 * buildResponsesDeltaInput :4520-4552 (:4573-4605) sends what follows the
 * continued response.
 */
function replayedTurnItems(
	assistant: Record<string, unknown>,
	responseItems: readonly unknown[],
	outputs: ReadonlySet<string>,
	model: PiChatHistoryModel,
): { items: unknown[]; calls: Map<string, string> } | undefined {
	const blocks = Array.isArray(assistant.content)
		? assistant.content.map(object)
		: [];
	const calls = blocks.flatMap((block) =>
		block?.type === "toolCall" && typeof block.id === "string" ? [block] : [],
	);
	const replayed = piResponsesReplayedCalls(
		assistant,
		calls.map((block) => block.id as string),
		calls.map((block) =>
			piToolCallWireId(block.id as string, model, assistant),
		),
		model,
	);
	const types = new Map<string, string>();
	if (!replayed) return { items: [], calls: types };
	const items: unknown[] = [];
	const orphans = replayed.wireCalls
		.slice(0, replayed.stored)
		.flatMap((id, index) => (outputs.has(id) ? [] : [index]));
	if (orphans.length) {
		// The placeholder follows its call. Only after the last stored item does
		// it leave the continued response intact; elsewhere OMP sends the full
		// request instead.
		const last = object(responseItems.at(-1));
		const id = replayed.wireCalls[orphans[0]];
		if (
			orphans.length !== 1 ||
			orphans[0] !== replayed.stored - 1 ||
			(last?.type !== "function_call" && last?.type !== "custom_tool_call") ||
			last.call_id !== id
		)
			return undefined;
		items.push({
			type:
				last.type === "custom_tool_call"
					? "custom_tool_call_output"
					: "function_call_output",
			call_id: id,
			output: ORPHAN_TOOL_CALL_PLACEHOLDER,
		});
	}
	// A tool-name prefix needs the catalog's name limit, which is not known here.
	if (object(model.compat)?.toolNamePrefix) return undefined;
	for (let index = replayed.stored; index < replayed.calls.length; index++) {
		const id = replayed.wireCalls[index];
		const block = calls.find((call) => call.id === replayed.calls[index]);
		// Custom and computer calls encode differently; a call the tail does not
		// answer gets an output this encoder does not model.
		if (
			!block ||
			typeof block.name !== "string" ||
			block.customWireName !== undefined ||
			object(block.providerMetadata)?.type === "computer" ||
			!outputs.has(id)
		)
			return undefined;
		items.push({
			type: "function_call",
			call_id: id,
			name: block.name,
			...(block.namespace ? { namespace: block.namespace } : {}),
			arguments: JSON.stringify(block.arguments) ?? "null",
		});
		types.set(id, "function_call");
	}
	return { items, calls: types };
}

/**
 * Encode only the appended user/developer messages and paired tool results.
 * Unlike the full-request structural fence, a stored-response continuation must
 * prove the complete delta content. If a host rewrite cannot be represented,
 * refuse the continuation rather than passing the rewritten content through.
 * OMP 18.12.3: openai-codex-responses.ts:4989-5024,5091-5102;
 * openai-shared.ts:1843-1892,2671-2784; utils/harmony-leak.ts:23-57.
 *
 * `messages` and `assistant` carry the call and result ids transformMessages
 * gives them (piDeduplicatedToolCallIds). When the continued response reused a
 * call id, the delta starts with the items replayedTurnItems describes.
 */
export function piEncodeChainTail(
	messages: readonly unknown[],
	assistant: Record<string, unknown>,
	responseItems: readonly unknown[],
	model: PiChatHistoryModel & { identity?: unknown },
	ompHostVersion?: string,
): unknown[] | undefined {
	const harmony = object(model.identity)?.class === "gpt-oss";
	const text = (value: string) => {
		const wellFormed = value.replace(
			/[\uD800-\uDBFF](?![\uDC00-\uDFFF])|(?<![\uD800-\uDBFF])[\uDC00-\uDFFF]/g,
			"\uFFFD",
		);
		return harmony
			? wellFormed.replace(
					/<\|(start|end|message|channel|constrain|return|call)\|>/g,
					"<\\|$1\\|>",
				)
			: wellFormed;
	};
	/** The text of a tool output, in JSON where the model needs that. */
	const toolOutput = (
		values: readonly TailText[],
		result: Record<string, unknown>,
	): TailText => {
		const joined = mapText(joinText(values), text);
		// openai-shared.ts wrapToolResultAsJson; the switch is newer than 19.1.0.
		if (!object(model.compat)?.wrapToolResultJson) return joined;
		const [open, close] = [`{"${result.isError ? "error" : "output"}":"`, '"}'];
		const inner = mapText(joined, (part) => JSON.stringify(part).slice(1, -1));
		return typeof inner === "string"
			? open + inner + close
			: new PiRichTextRowText([
					{ exact: open },
					...inner.tokens,
					{ exact: close },
				]);
	};
	const supportsImages = model.input?.includes("image") === true;
	const image = (block: Record<string, unknown>) => {
		const detail =
			block.detail === "original" &&
			object(model.compat)?.supportsImageDetailOriginal !== true
				? "auto"
				: (block.detail ?? "auto");
		const file = object(block.providerFile);
		if (file?.provider === "openai" && typeof file.id === "string" && file.id)
			return { type: "input_image", detail, file_id: file.id };
		if (
			typeof block.url !== "string" &&
			(typeof block.mimeType !== "string" || typeof block.data !== "string")
		)
			return undefined;
		return {
			type: "input_image",
			detail,
			image_url: block.url ?? `data:${block.mimeType};base64,${block.data}`,
		};
	};
	const outputs = new Set<string>();
	for (const value of messages) {
		const message = object(value);
		if (
			message?.role !== "toolResult" ||
			typeof message.toolCallId !== "string"
		)
			continue;
		const id = piToolCallWireId(message.toolCallId, model, assistant);
		if (id) outputs.add(id);
	}
	const replayed = replayedTurnItems(assistant, responseItems, outputs, model);
	if (!replayed) return undefined;
	// The rows Oh My Pi makes of the messages, before the provider encodes them.
	const rows: Record<string, unknown>[] = [];
	for (const value of messages) {
		let message = object(value);
		if (!message || message.providerPayload !== undefined) return undefined;
		// OMP omits an interrupted assistant with no text or tool call, unless
		// it carries request controls the next request must replay.
		// coding-agent messages.ts, case "assistant" (v19.4.3): userInterrupted
		// && !interruptedNext && source.content.length === 0 &&
		// m.requestControls === undefined returns [].
		if (
			message.role === "assistant" &&
			piOmitsTruncatedAssistant(message) &&
			!(
				message.stopReason === "aborted" &&
				message.requestControls !== undefined
			)
		)
			continue;
		// Oh My Pi 19.4.2 and later builds this row from `richText`, not from
		// `content`: its text is matched by the list's exact strings around the
		// atoms it renders. Older hosts ignore the field.
		if (
			piUserRowFromRichText(message) &&
			!ompVersionBefore(ompHostVersion, PI_OMP_RICH_TEXT_SINCE)
		) {
			const pattern = harmony ? undefined : piRichTextRowPattern(message);
			if (!pattern || "refusal" in pattern) return undefined;
			rows.push({
				role: "user",
				content: [
					{ type: "text", text: new PiRichTextRowText(pattern.tokens) },
					...(Array.isArray(message.content)
						? message.content.filter((part) => object(part)?.type === "image")
						: []),
				],
			});
			continue;
		}
		message = piOmpUserHistory(message, ompHostVersion);
		if (message.role === "custom" || message.role === "hookMessage") {
			// The context hook sees the persisted custom message, before OMP turns
			// it into a provider row. A message the host leaves out has no row.
			if (piOmpExcludedCustom(message, ompHostVersion, model)) continue;
			if (typeof message.customType !== "string") return undefined;
			if (piOmpIncomingAgentMessage(message, ompHostVersion)) {
				// One user row on every Responses provider, images included.
				const row = object(
					piAgentHistory([message], model.api, ompHostVersion)[0],
				);
				if (!row) return undefined;
				message = row;
			} else if (message.attribution === "user") {
				// Only the user-attributed kinds whose exact row is modelled; any
				// other kind may wrap its text differently.
				const row =
					message.role === "custom"
						? piOmpUserCustomRow(message, ompHostVersion)
						: undefined;
				if (!row) return undefined;
				// The host sends a custom message's text as a block, blank or not.
				message = {
					...row,
					content:
						typeof row.content === "string"
							? [{ type: "text", text: row.content }]
							: row.content,
				};
			} else {
				// Do not guess rows for image-bearing messages that expand to more
				// than one provider item.
				const converted = piAgentHistory([message], model.api, ompHostVersion);
				const developer = object(converted[0]);
				if (
					converted.length !== 1 ||
					!developer ||
					!piIsDeveloperHistory(developer)
				)
					return undefined;
				// Codex keeps the developer role of these rows; plain and Azure
				// Responses send them as user.
				message = {
					...developer,
					role: model.api === "openai-codex-responses" ? "developer" : "user",
				};
			}
		}
		// Any other message, such as a shell command, has a text only the host
		// knows, so it may not reach the folding below either.
		if (!["user", "developer", "toolResult"].includes(String(message.role)))
			return undefined;
		rows.push(message);
	}
	const items: unknown[] = [...replayed.items];
	// Only the custom API names of other extensions leave open whether the host
	// folds, and a request of theirs never continues a stored response.
	const history =
		piOmpFoldsUserMessages(model, ompHostVersion) === "always"
			? piOmpFoldedHistory(rows, ompHostVersion)
			: rows;
	for (const value of history) {
		const message = object(value);
		if (!message) return undefined;
		const user = message.role !== "toolResult";
		const content =
			typeof message.content === "string" && user
				? [{ type: "text", text: message.content }]
				: message.content;
		if (!Array.isArray(content)) return undefined;
		const texts: TailText[] = [];
		const images: unknown[] = [];
		const ordered: unknown[] = [];
		for (const value of content) {
			const block = object(value);
			if (block?.type === "text" && isTailText(block.text)) {
				texts.push(block.text);
				ordered.push({
					type: "input_text",
					text: toolOutput([block.text], message),
				});
			} else if (block?.type === "image") {
				const encoded = image(block);
				if (!encoded) return undefined;
				images.push(encoded);
				if (supportsImages) ordered.push(encoded);
			} else return undefined;
		}
		if (user) {
			// User input groups text before images; tool output retains block order.
			const input: unknown[] = texts
				.filter((value) => typeof value !== "string" || value.trim())
				.map((value) => ({ type: "input_text", text: mapText(value, text) }));
			if (supportsImages) input.push(...images);
			else if (images.length)
				input.push({ type: "input_text", text: OMITTED_IMAGE });
			if (input.length) items.push({ role: message.role, content: input });
			continue;
		}
		if (
			typeof message.toolCallId !== "string" ||
			message.providerMetadata !== undefined
		)
			return undefined;
		const id = piToolCallWireId(message.toolCallId, model, assistant);
		const callType = id
			? (replayed.calls.get(id) ??
				responseItems.map(object).find((item) => item?.call_id === id)?.type)
			: undefined;
		if (
			!id ||
			(callType !== "function_call" && callType !== "custom_tool_call")
		)
			return undefined;
		if (images.length && !supportsImages) {
			const only = texts.length === 1 ? texts[0] : undefined;
			// An empty text leaves no line of its own in front of the note.
			if (only === "") texts.pop();
			texts.push(OMITTED_IMAGE);
		}
		const output =
			images.length && supportsImages ? ordered : toolOutput(texts, message);
		items.push({
			type:
				callType === "custom_tool_call"
					? "custom_tool_call_output"
					: "function_call_output",
			call_id: id,
			output,
		});
	}
	return items;
}
