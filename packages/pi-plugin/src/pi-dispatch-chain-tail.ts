import {
	piAgentHistory,
	piIsDeveloperHistory,
	piOmpExcludedCustom,
} from "./pi-dispatch-agent-history";
import { piOmitsTruncatedAssistant } from "./pi-dispatch-assistant-history";
import type { PiChatHistoryModel } from "./pi-dispatch-chat-history";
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
	const items: unknown[] = [...replayed.items];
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
			const input: unknown[] = [
				{
					type: "input_text",
					text: new PiRichTextRowText(
						pattern.tokens.map((token) =>
							"exact" in token ? { exact: text(token.exact) } : token,
						),
					),
				},
			];
			const images: unknown[] = [];
			for (const part of Array.isArray(message.content)
				? message.content
				: []) {
				const block = object(part);
				if (block?.type !== "image") continue;
				const encoded = image(block);
				if (!encoded) return undefined;
				images.push(encoded);
			}
			if (supportsImages) input.push(...images);
			else if (images.length)
				input.push({ type: "input_text", text: OMITTED_IMAGE });
			items.push({ role: "user", content: input });
			continue;
		}
		message = piOmpUserHistory(message, ompHostVersion);
		if (message.role === "custom" || message.role === "hookMessage") {
			// The context hook sees the persisted custom message, before OMP turns
			// it into a provider row. A message the host leaves out has no row.
			if (piOmpExcludedCustom(message, ompHostVersion)) continue;
			if (typeof message.customType !== "string") return undefined;
			if (message.attribution === "user") {
				// Only the user-attributed kinds whose exact row is modelled; any
				// other kind may wrap its text differently.
				const row =
					message.role === "custom"
						? piOmpUserCustomRow(message, ompHostVersion)
						: undefined;
				if (!row) return undefined;
				message = row;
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
				// OMP's coding-agent conversion turns an incoming IRC notice into a
				// user row from 18.18.9 on every Responses provider (messages.ts,
				// case "custom": ircIncoming). Earlier hosts send it as a generic
				// custom row, which Codex encodes as developer. Other
				// agent-attributed custom messages stay developer rows on Codex.
				const ircIncomingAsUser =
					message.role === "custom" &&
					message.customType === "irc:incoming" &&
					!ompVersionBefore(ompHostVersion, [18, 18, 9]);
				message = {
					...developer,
					role:
						model.api === "openai-codex-responses" && !ircIncomingAsUser
							? "developer"
							: "user",
				};
			}
		}
		const user = message.role === "user" || message.role === "developer";
		if (!user && message.role !== "toolResult") return undefined;
		const content =
			typeof message.content === "string" && user
				? [{ type: "text", text: message.content }]
				: message.content;
		if (!Array.isArray(content)) return undefined;
		const texts: string[] = [];
		const images: unknown[] = [];
		const ordered: unknown[] = [];
		for (const value of content) {
			const block = object(value);
			if (block?.type === "text" && typeof block.text === "string") {
				texts.push(block.text);
				if (!user || block.text.trim())
					ordered.push({ type: "input_text", text: text(block.text) });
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
				.filter((value) => value.trim())
				.map((value) => ({ type: "input_text", text: text(value) }));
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
		const joined = texts.join("\n");
		const output =
			images.length && supportsImages
				? ordered
				: text(
						images.length && !supportsImages
							? joined
								? `${joined}\n${OMITTED_IMAGE}`
								: OMITTED_IMAGE
							: joined,
					);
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
