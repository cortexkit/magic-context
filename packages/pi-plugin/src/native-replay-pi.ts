import {
	stripLegacyAssistantText,
	stripPersistedAssistantText,
	stripWellFormedLeadingTagPrefix,
} from "@magic-context/core/hooks/magic-context/tag-content-primitives";
import { sessionLog } from "@magic-context/core/shared/logger";
import { isRecord } from "@magic-context/core/shared/record-type-guard";

import {
	isUnsignedThinking,
	type LiftedItemMatch,
	type LiftedSpan,
	matchLiftedMessage,
	matchLiftedReplyWithoutText,
	matchLiftedSpanAcrossItems,
	mayHoldSpanAcrossItems,
} from "./lifted-reasoning-pi";
import {
	concatenateOutputText,
	isPiDropPlaceholder,
	isPiResponsesTextPhase,
} from "./pi-responses-output-text";
import { isPiSystemEntry } from "./system-entry-pi";

export { isPiDropPlaceholder };

/** The only argument of a call whose arguments were replaced by plain text. */
export const REPLACED_TOOL_INPUT_KEY = "__magic_context_replacement__";

const TAG_LABEL = /^§\d+§ /u;
const RESPONSES_APIS = new Set([
	"openai-responses",
	"azure-openai-responses",
	"openai-codex-responses",
]);

/**
 * Whether Oh My Pi's replay of a native output text stands for a prepared
 * text block: the item carries the exact prepared text, or the legacy native
 * form without the label. Dispatch still compares the chosen wire bytes exactly.
 */
export function nativeTextMatchesBlock(
	nativeText: string,
	blockText: string,
): boolean {
	return (
		nativeText === blockText || nativeText === blockText.replace(TAG_LABEL, "")
	);
}

/**
 * Whether a native output text belongs to an unsigned text block that Oh My
 * Pi's assistant-message hook produced. Oh My Pi removes a block's
 * `textSignature` whenever that hook changes its text, and our hook changes
 * text only to remove tag notation the model copied. The native text cleaned
 * by either the current or legacy hook must match the block. This covers both
 * ways Oh My Pi stores the result: up to 18.18 the native item keeps the model's original
 * bytes, and from 18.19.0 Oh My Pi also copies the cleaned text into the
 * native item, so native and block hold the same bytes. Any other difference
 * (another edit, tag notation or surrounding whitespace left in the native
 * text) fails the relation.
 */
export function hookCleanedTextMatchesBlock(
	nativeText: string,
	blockText: string,
): boolean {
	return (
		nativeTextMatchesBlock(
			stripPersistedAssistantText(nativeText),
			blockText,
		) || nativeTextMatchesBlock(stripLegacyAssistantText(nativeText), blockText)
	);
}

type NativeEnvelope = {
	message: Record<string, unknown>;
	payload: Record<string, unknown>;
	items: unknown[];
};

type ToolCallIdentity = {
	callId: string;
	itemId?: string;
};

type ToolCallMatch = {
	index: number;
	item: Record<string, unknown>;
	kind: "function_call" | "custom_tool_call";
};

function getNativeEnvelope(message: unknown): NativeEnvelope | undefined {
	if (!isRecord(message) || isPiSystemEntry(message)) return undefined;
	const payload = message.providerPayload;
	if (
		!isRecord(payload) ||
		payload.type !== "openaiResponsesHistory" ||
		!Array.isArray(payload.items)
	) {
		return undefined;
	}
	return { message, payload, items: payload.items };
}

function parseToolCallId(toolCallId: string): ToolCallIdentity | undefined {
	if (toolCallId.length === 0) return undefined;

	const separator = toolCallId.indexOf("|");
	if (separator === -1) return { callId: toolCallId };
	if (
		separator === 0 ||
		separator === toolCallId.length - 1 ||
		toolCallId.indexOf("|", separator + 1) !== -1
	) {
		return undefined;
	}
	return {
		callId: toolCallId.slice(0, separator),
		itemId: toolCallId.slice(separator + 1),
	};
}

function findNativeToolCall(
	items: unknown[],
	identity: ToolCallIdentity,
): ToolCallMatch | undefined {
	let match: ToolCallMatch | undefined;
	let matchingCallIds = 0;

	for (let index = 0; index < items.length; index += 1) {
		const item = items[index];
		if (!isRecord(item)) continue;
		const kind = item.type;
		if (kind !== "function_call" && kind !== "custom_tool_call") continue;
		if (item.call_id !== identity.callId) continue;
		matchingCallIds++;
		if (
			identity.itemId !== undefined &&
			typeof item.id === "string" &&
			item.id.length > 0 &&
			item.id !== identity.itemId
		) {
			continue;
		}
		if (match !== undefined) return undefined;
		match = { index, item, kind };
	}

	// OMP synthesizes block ids when the captured native item has no id.
	if (
		match &&
		(typeof match.item.id !== "string" || match.item.id.length === 0) &&
		matchingCallIds !== 1
	) {
		return undefined;
	}
	return match;
}

export function rewriteNativeToolInput(
	message: unknown,
	toolCallId: string,
	input: Record<string, unknown>,
): void {
	const envelope = getNativeEnvelope(message);
	if (!envelope) return;

	const identity = parseToolCallId(toolCallId);
	if (!identity) return;
	const match = findNativeToolCall(envelope.items, identity);
	if (!match) return;

	const field = match.kind === "function_call" ? "arguments" : "input";
	let nextValue: string | undefined;
	if (match.kind === "function_call") {
		try {
			nextValue = JSON.stringify(input);
		} catch {
			return;
		}
	} else {
		nextValue = typeof input.input === "string" ? input.input : "";
	}
	if (typeof nextValue !== "string" || match.item[field] === nextValue) return;

	const items = envelope.items.slice();
	items[match.index] = { ...match.item, [field]: nextValue };
	envelope.message.providerPayload = { ...envelope.payload, items };
}

function textIdentity(
	part: unknown,
): { id: string; phase: unknown } | undefined {
	if (
		!isRecord(part) ||
		part.type !== "text" ||
		typeof part.textSignature !== "string"
	)
		return undefined;
	try {
		const signature: unknown = JSON.parse(part.textSignature);
		if (
			isRecord(signature) &&
			signature.v === 1 &&
			typeof signature.id === "string" &&
			signature.id.length > 0 &&
			(signature.phase === undefined || isPiResponsesTextPhase(signature.phase))
		) {
			return { id: signature.id, phase: signature.phase };
		}
	} catch {}
	return undefined;
}

type NativeTextSlot = { itemIndex: number; text: string };

/**
 * Pair every typed text block with the native output text that Oh My Pi
 * replays in its place, in order, as the dispatch check pairs them
 * (`piResponsesAssistantTexts`). Undefined unless they pair one to one.
 */
function nativeTextSlots(
	content: readonly unknown[],
	items: readonly unknown[],
): NativeTextSlot[] | undefined {
	const slots: NativeTextSlot[] = [];
	for (let itemIndex = 0; itemIndex < items.length; itemIndex++) {
		const item = items[itemIndex];
		if (!isRecord(item)) return undefined;
		if (
			item.type === "reasoning" ||
			item.type === "function_call" ||
			item.type === "custom_tool_call"
		)
			continue;
		if (
			item.type !== "message" ||
			item.role !== "assistant" ||
			!Array.isArray(item.content)
		)
			return undefined;
		if (item.content.length === 0) continue;
		const text = concatenateOutputText(item.content);
		if (text === undefined) return undefined;
		slots.push({ itemIndex, text });
	}
	const blocks = content.filter(
		(block) => isRecord(block) && block.type === "text",
	).length;
	return slots.length === blocks ? slots : undefined;
}

/**
 * The native output that an unsigned text block replays as, when Oh My Pi's
 * assistant-message hook explains the missing signature (see
 * `hookCleanedTextMatchesBlock`): the hook's cleanup of the native text must
 * equal the text the block had before this pass. Up to Oh My Pi 18.18 the
 * native text still holds the model's original bytes there; from 18.19.0 it
 * holds the cleaned text, the same bytes as the block. Either way Oh My Pi
 * replays that native item in place of the block, so any edit of the block
 * (a drop placeholder, compression) has to go into it. Every other text block must also fit its
 * positional item, so the pairing cannot shift onto another item: a signed
 * block by its id and phase, an unsigned one by the same hook relation. (The
 * dispatch check also compares a signed block's text, so it can still refuse
 * a turn this pairing accepts.)
 */
function hookRewrittenSlot(
	previous: readonly unknown[],
	partIndex: number,
	items: readonly unknown[],
): NativeTextSlot | undefined {
	const slots = nativeTextSlots(previous, items);
	if (!slots) return undefined;
	let ordinal = 0;
	let target: NativeTextSlot | undefined;
	for (let index = 0; index < previous.length; index++) {
		const block = previous[index];
		if (!isRecord(block) || block.type !== "text") continue;
		const slot = slots[ordinal++];
		const item = items[slot.itemIndex] as Record<string, unknown>;
		if (typeof block.text !== "string") return undefined;
		if ("textSignature" in block) {
			const identity = textIdentity(block);
			if (
				index === partIndex ||
				!identity ||
				item.id !== identity.id ||
				item.phase !== identity.phase
			)
				return undefined;
			continue;
		}
		if (!hookCleanedTextMatchesBlock(slot.text, block.text)) return undefined;
		if (index !== partIndex) continue;
		target = slot;
	}
	return target;
}

/** Whether an item is an assistant message with no visible text, which Oh My Pi does not replay. */
function emptyAssistantMessage(item: Record<string, unknown>): boolean {
	if (item.type !== "message" || item.role !== "assistant") return false;
	if (typeof item.content === "string") return !/\S/u.test(item.content);
	return (
		Array.isArray(item.content) &&
		!item.content.some(
			(part) =>
				isRecord(part) &&
				((part.type === "output_text" &&
					typeof part.text === "string" &&
					/\S/u.test(part.text)) ||
					(part.type === "refusal" &&
						typeof part.refusal === "string" &&
						/\S/u.test(part.refusal))),
		)
	);
}

/**
 * The stored native items Oh My Pi can send in place of this assistant turn,
 * or undefined when it always rebuilds the turn from its typed blocks. It
 * replays only a turn from the target's own api and model whose payload
 * belongs to the target provider and still holds some visible output
 * (openai-codex-responses.ts:4361-4416 and utils.ts:363-383, 681-692 in
 * 18.18.1). The OpenAI Responses lane can still rebuild such a turn when a
 * request does not replay native history, so only the request itself shows
 * which form went out; see `piNativeDropWireMismatch`.
 */
function replayableNativeItems(
	message: Record<string, unknown>,
	model: { api?: unknown; id?: unknown; provider?: unknown },
): unknown[] | undefined {
	const payload = message.providerPayload;
	if (
		message.api !== model.api ||
		message.model !== model.id ||
		!isRecord(payload) ||
		payload.type !== "openaiResponsesHistory" ||
		!Array.isArray(payload.items) ||
		(payload.provider ?? message.provider ?? model.provider) !== model.provider
	)
		return undefined;
	return payload.items.some(
		(item) =>
			!isRecord(item) ||
			(item.type !== "reasoning" && !emptyAssistantMessage(item)),
	)
		? payload.items
		: undefined;
}

/** The text of a signed block's own native item, found by id and phase. */
function signedItemText(
	block: Record<string, unknown>,
	items: readonly unknown[],
): string | undefined {
	const identity = textIdentity(block);
	if (!identity) return undefined;
	const matches = items.filter(
		(item) =>
			isRecord(item) &&
			item.type === "message" &&
			item.role === "assistant" &&
			item.id === identity.id &&
			item.phase === identity.phase,
	) as Record<string, unknown>[];
	const outputs =
		matches.length === 1 && Array.isArray(matches[0].content)
			? matches[0].content.filter(
					(output) => isRecord(output) && output.type === "output_text",
				)
			: [];
	return outputs.length === 0 ? undefined : concatenateOutputText(outputs);
}

/** A dropped part in a turn whose native items Oh My Pi may replay. */
export interface PiNativeDropExpectation {
	/** Position of the assistant message in the prepared messages. */
	message: number;
	/** Position among the visible text blocks of that message. */
	textOrdinal: number;
	/** The `[dropped §N§]` text the request must carry for this part. */
	placeholder: string;
	/** Text the part's own native output still holds instead, if any. */
	stale?: string;
}

/**
 * Every dropped part whose turn Oh My Pi may replay from stored native items,
 * with the native text that would go out in its place if the drop never
 * reached that item. A signed block finds its item by id and phase, the way
 * `rewriteNativeAssistantTexts` writes a signed edit; an unsigned block pairs
 * in order, as `nativeTextSlots` pairs it. Reads only; turns without a
 * placeholder are never listed.
 */
export function piNativeDropExpectations(
	messages: readonly unknown[],
	model: { api?: unknown; id?: unknown; provider?: unknown } | undefined,
): PiNativeDropExpectation[] {
	const expectations: PiNativeDropExpectation[] = [];
	if (!model || !RESPONSES_APIS.has(String(model.api))) return expectations;
	for (let index = 0; index < messages.length; index++) {
		const message = messages[index];
		if (
			!isRecord(message) ||
			message.role !== "assistant" ||
			!Array.isArray(message.content) ||
			!message.content.some(
				(block) =>
					isRecord(block) &&
					block.type === "text" &&
					typeof block.text === "string" &&
					isPiDropPlaceholder(block.text),
			)
		)
			continue;
		const items = replayableNativeItems(message, model);
		if (!items) continue;
		const slots = nativeTextSlots(message.content, items);
		// An item that stands for several text blocks has no one block's stale
		// text; the placeholder must still stand in it as a part of its own.
		const shared = itemSharedByTextBlocks(message.content, items);
		let ordinal = 0;
		for (const block of message.content) {
			if (!isRecord(block) || block.type !== "text") continue;
			const slot = slots?.[ordinal];
			ordinal++;
			if (typeof block.text !== "string" || !isPiDropPlaceholder(block.text))
				continue;
			const native = shared
				? undefined
				: "textSignature" in block
					? signedItemText(block, items)
					: slot?.text;
			expectations.push({
				message: index,
				textOrdinal: ordinal - 1,
				placeholder: block.text,
				...(native !== undefined && native !== block.text
					? { stale: native }
					: {}),
			});
		}
	}
	return expectations;
}

/** Every assistant output text in a Responses request body, or undefined without input items. */
function wireAssistantTexts(
	payload: unknown,
): { parts: Set<string>; joined: Set<string> } | undefined {
	const input = isRecord(payload) ? payload.input : undefined;
	if (!Array.isArray(input)) return undefined;
	const parts = new Set<string>();
	const joined = new Set<string>();
	for (const item of input) {
		if (!isRecord(item) || item.role !== "assistant") continue;
		if (typeof item.content === "string") parts.add(item.content);
		else if (Array.isArray(item.content)) {
			const outputs = item.content.filter(
				(part) => isRecord(part) && part.type === "output_text",
			);
			const text =
				outputs.length > 1 ? concatenateOutputText(outputs) : undefined;
			if (text !== undefined) joined.add(text);
			for (const part of item.content)
				if (isRecord(part) && typeof part.text === "string")
					parts.add(part.text);
		}
	}
	return { parts, joined };
}

/**
 * Name the first dropped part that the request about to be sent does not
 * carry as its placeholder, or that still carries its stale native text.
 * Oh My Pi sends a turn either as its stored native items or rebuilt from its
 * typed blocks, and either form must hold the placeholder; only the request
 * shows which form it took. A placeholder names one tag, so it cannot stand
 * in for another part. This holds whether or not the turn structure itself
 * could be compared, and with no expectations it never refuses.
 */
export function piNativeDropWireMismatch(
	payload: unknown,
	expectations: readonly PiNativeDropExpectation[] | undefined,
): string | undefined {
	return piNativeDropWireDifference(payload, expectations)?.detail;
}

export function piNativeDropWireDifference(
	payload: unknown,
	expectations: readonly PiNativeDropExpectation[] | undefined,
	readOriginal?: (expectation: PiNativeDropExpectation) => string | undefined,
): { detail: string; replayedChars?: number } | undefined {
	if (!expectations?.length) return undefined;
	const texts = wireAssistantTexts(payload);
	let difference: { detail: string; replayedChars?: number } | undefined;
	for (const expected of expectations) {
		const missing = !texts?.parts.has(expected.placeholder);
		// Check joined text for stale native replay without accepting a split
		// placeholder: the drop rewrite still emits one exact part.
		const stale =
			expected.stale ?? (missing ? readOriginal?.(expected) : undefined);
		// A resend of the dropped message may now include its prepared ordinal.
		// Match only that drop's own ordinal, not matching prose in another reply.
		const labelled =
			missing && stale !== undefined
				? `${expected.placeholder.slice("[dropped ".length, -1)} ${stripWellFormedLeadingTagPrefix(stale)}`
				: undefined;
		const present =
			stale !== undefined &&
			(texts?.parts.has(stale) ||
				texts?.joined.has(stale) ||
				(labelled !== undefined &&
					(texts?.parts.has(labelled) || texts?.joined.has(labelled))));
		if (!missing && !present) continue;
		difference ??= {
			detail: `message=${expected.message} comparison=native_drop`,
		};
		// A missing placeholder by itself does not prove that the original left
		// the host. Require the exact stale text paired with that missing drop.
		if (missing && present) {
			difference.replayedChars = stale.length;
			break;
		}
	}
	return difference;
}

/** Replace one stored item in the prepared copy of a message's native history. */
function replaceNativeItem(
	envelope: NativeEnvelope,
	itemIndex: number,
	item: Record<string, unknown>,
): void {
	// Copy only the path to the item. Every other item keeps its bytes and
	// relative order, and the session file is never touched.
	const items = envelope.items.slice();
	items[itemIndex] = item;
	envelope.items = items;
	envelope.payload = { ...envelope.payload, items };
	envelope.message.providerPayload = envelope.payload;
}

/** Remove one stored item from the prepared copy of a message's native history. */
function removeNativeItem(envelope: NativeEnvelope, itemIndex: number): void {
	// As `replaceNativeItem`: every other item keeps its bytes and relative
	// order, and the session file is never touched.
	const items = envelope.items.filter((_, index) => index !== itemIndex);
	envelope.items = items;
	envelope.payload = { ...envelope.payload, items };
	envelope.message.providerPayload = envelope.payload;
}

/** The provider Oh My Pi's assistant-message hook is given for this message. */
function hookProvider(message: Record<string, unknown>): string {
	return typeof message.provider === "string" ? message.provider : "unknown";
}

/**
 * Mirror text edits into a stored item that stands for several text blocks,
 * some of which Oh My Pi's assistant-message hook rewrote (read by
 * `matchLiftedMessage` with `pieces`). The host could not copy the hook's
 * cleaned texts into such an item, so no single block owns it and the
 * per-block mirroring below cannot write it. When any of its text blocks
 * changed in this pass (a drop placeholder, compressed text), the item's text
 * becomes the blocks' current texts in order, without the label tagging puts
 * in front (`writeBlockTextsIntoItem`). The inline reasoning spans leave with
 * the old text, as they do when the edit of a single text block replaces its
 * item's whole text.
 *
 * This reads the message as it was before the pass's text edits. When
 * reasoning clearing already emptied its thinking blocks (it empties them in
 * place, so the earlier copy shows it too), the message no longer reads and
 * `stripEmptiedLiftedSpans` makes the same write at the end of the pass.
 *
 * Returns the content indices of the item's text blocks, which the caller
 * then leaves alone, or undefined when the message is not read this way.
 */
function rebuildHookRewrittenItem(
	envelope: NativeEnvelope,
	previous: readonly unknown[],
	rewritten: Set<string> | undefined,
): ReadonlySet<number> | undefined {
	if (
		!previous.some(
			(block) =>
				isRecord(block) && block.type === "text" && !("textSignature" in block),
		)
	)
		return undefined;
	const read = matchLiftedMessage(
		previous,
		envelope.items,
		hookProvider(envelope.message),
	)?.[0];
	if (!read?.pieces) return undefined;
	const content = envelope.message.content as unknown[];
	const texts: string[] = [];
	let changed = false;
	for (const index of read.textBlocks) {
		const part = content[index];
		const before = previous[index];
		if (
			!isRecord(part) ||
			part.type !== "text" ||
			typeof part.text !== "string" ||
			!isRecord(before) ||
			typeof before.text !== "string"
		)
			return undefined;
		const text = part.text.replace(TAG_LABEL, "");
		if (text !== before.text.replace(TAG_LABEL, "")) changed = true;
		texts.push(text);
	}
	const handled = new Set(read.textBlocks);
	if (!changed) return handled;
	const item = envelope.items[read.itemIndex] as Record<string, unknown>;
	if (!isRecord((item.content as unknown[])[0])) return undefined;
	const replacedKey = storedItemKey(item);
	if (replacedKey !== undefined) rewritten?.add(replacedKey);
	writeBlockTextsIntoItem(envelope, read.itemIndex, texts);
	return handled;
}

/**
 * Write the current texts of the text blocks a stored item stands for into
 * that item, one output_text part per block in block order, each part a copy
 * of the item's first part with its text replaced. This is the form Oh My Pi
 * itself stores for a reply whose text blocks it can pair with output_text
 * parts, and it keeps a drop placeholder a part of its own: the request check
 * finds a dropped block by its exact `[dropped §N§]` part
 * (`piNativeDropWireMismatch`), and the host joins the parts without
 * separators, so the text the model sees is the blocks' texts in order.
 */
function writeBlockTextsIntoItem(
	envelope: NativeEnvelope,
	itemIndex: number,
	texts: readonly string[],
): void {
	const item = envelope.items[itemIndex] as Record<string, unknown>;
	const first = (item.content as Record<string, unknown>[])[0];
	replaceNativeItem(envelope, itemIndex, {
		...item,
		content: texts.map((text) => ({ ...first, text })),
	});
}

/**
 * Whether the one stored message item of a reply stands for several of its
 * text blocks, at least one of which Oh My Pi's assistant-message hook
 * rewrote: the shape `matchLiftedMessage` reads with `pieces`. No text block
 * owns such an item, so one block's edit cannot be written over it and its
 * text is not one block's own native text.
 */
function itemSharedByTextBlocks(
	content: readonly unknown[],
	items: readonly unknown[],
): boolean {
	const texts = content.filter(
		(block): block is Record<string, unknown> =>
			isRecord(block) && block.type === "text",
	);
	return (
		texts.length > 1 &&
		texts.some((block) => !("textSignature" in block)) &&
		items.filter((item) => isRecord(item) && item.type === "message").length ===
			1
	);
}

/**
 * The text of every text block of a message in order, without the label
 * tagging puts in front, or undefined when a text block holds no string.
 */
function textBlockTexts(content: readonly unknown[]): string[] | undefined {
	const texts: string[] = [];
	for (const block of content) {
		if (!isRecord(block) || block.type !== "text") continue;
		if (typeof block.text !== "string") return undefined;
		texts.push(block.text.replace(TAG_LABEL, ""));
	}
	return texts;
}

/**
 * Mirror prepared text edits without converting or discarding opaque native history.
 *
 * A signed block finds its native item by the signature's id and phase. With
 * `unsignedEdits` (Oh My Pi only), an edited block whose signature the host's
 * assistant-message hook removed (a drop placeholder, caveman compression,
 * stripped inline thinking) also gets its new text mirrored, into the native
 * item that hook left behind (see `hookRewrittenSlot`). Without that, the host
 * would replay the text from before the edit, and the dispatch check would
 * refuse every later turn of the session.
 */
export function rewriteNativeAssistantTexts(
	message: unknown,
	previous: unknown,
	sessionId?: string,
	options: {
		unsignedEdits?: boolean;
		/**
		 * Collects, for every stored message item this call replaces, the key
		 * of the item as it was before (id, phase and text, as the lifted
		 * snapshot keys it), so the end of the pass knows which items it
		 * rewrote even after a later lane replaces the item object again (see
		 * `stripEmptiedLiftedSpans`).
		 */
		rewritten?: Set<string>;
	} = {},
): void {
	const envelope = getNativeEnvelope(message);
	if (
		envelope?.message.role !== "assistant" ||
		!isRecord(previous) ||
		!Array.isArray(previous.content) ||
		!Array.isArray(envelope.message.content)
	)
		return;
	const content = envelope.message.content;
	// Pair unsigned blocks against the items as they arrived; the signed
	// rewrites below replace text only, so positions stay valid.
	const arrivedItems = envelope.items;
	const omp = options.unsignedEdits === true;
	const unsignedEdits =
		omp &&
		RESPONSES_APIS.has(String(envelope.message.api)) &&
		envelope.payload.dt === true;
	const rebuilt = unsignedEdits
		? rebuildHookRewrittenItem(envelope, previous.content, options.rewritten)
		: undefined;
	// The rebuild could not read a message whose one stored message item
	// stands for several text blocks (reasoning clearing emptied its thinking
	// in place). Writing a signed block's new text over that whole item would
	// take the other blocks' text out of it, so the item is left to the end of
	// the pass, which reads it from the snapshot taken before any edit
	// (`stripEmptiedLiftedSpans`).
	const sharedUnread =
		unsignedEdits &&
		rebuilt === undefined &&
		itemSharedByTextBlocks(previous.content, arrivedItems);
	for (let index = 0; index < content.length; index++) {
		if (rebuilt?.has(index)) continue;
		const part = content[index];
		const before = previous.content[index];
		if (
			!isRecord(part) ||
			part.type !== "text" ||
			typeof part.text !== "string" ||
			!isRecord(before) ||
			before.type !== "text" ||
			typeof before.text !== "string"
		)
			continue;
		// Label-only changes are decided after all text and thinking edits, once
		// the pass knows which native messages can change their cached bytes.
		if (
			part.text.replace(/^§\d+§ /u, "") === before.text.replace(/^§\d+§ /u, "")
		)
			continue;
		const identity = textIdentity(part);
		if (identity === undefined && unsignedEdits && !("textSignature" in part)) {
			const slot = hookRewrittenSlot(previous.content, index, arrivedItems);
			if (slot) {
				// Keep the item's id, phase and every other field; only its one
				// output text becomes the block's new text. The final replay step
				// decides whether to add the prepared label separately.
				const item = envelope.items[slot.itemIndex] as Record<string, unknown>;
				const first = (item.content as Record<string, unknown>[])[0];
				const outputs = [{ ...first, text: part.text.replace(TAG_LABEL, "") }];
				const replacedKey = storedItemKey(item);
				if (replacedKey !== undefined) options.rewritten?.add(replacedKey);
				replaceNativeItem(envelope, slot.itemIndex, {
					...item,
					content: outputs,
				});
				continue;
			}
		}
		if (sharedUnread && identity !== undefined) continue;
		const sameIdentity = (value: unknown) => {
			const other = textIdentity(value);
			return (
				identity !== undefined &&
				other?.id === identity.id &&
				other.phase === identity.phase
			);
		};
		const matches = envelope.items.flatMap((item, itemIndex) =>
			isRecord(item) &&
			item.type === "message" &&
			item.role === "assistant" &&
			identity !== undefined &&
			item.id === identity.id &&
			item.phase === identity.phase
				? [{ item, itemIndex }]
				: [],
		);
		const match = matches[0];
		const nativeContent = match?.item.content;
		const outputs = Array.isArray(nativeContent)
			? nativeContent.flatMap((output, outputIndex) =>
					isRecord(output) &&
					output.type === "output_text" &&
					typeof output.text === "string"
						? [{ output, outputIndex }]
						: [],
				)
			: [];
		// Only collapse a multi-part item if it contains nothing but the text
		// of the original block. The single-part path keeps any other content.
		const multipartText =
			omp && outputs.length > 1 && Array.isArray(nativeContent)
				? concatenateOutputText(nativeContent)
				: undefined;
		if (
			!identity ||
			content.filter(sameIdentity).length !== 1 ||
			previous.content.filter(sameIdentity).length !== 1 ||
			matches.length !== 1 ||
			(outputs.length !== 1 &&
				(multipartText === undefined ||
					!nativeTextMatchesBlock(multipartText, before.text)))
		) {
			if (sessionId)
				sessionLog(
					sessionId,
					`native assistant text replay skipped: missing or ambiguous id/phase match at part ${index} (items=${matches.length}, outputs=${outputs.length}); retaining native history for dispatch validation`,
				);
			continue;
		}
		const { output, outputIndex } = outputs[0];
		if ((multipartText ?? output.text) === part.text) continue;
		const nextContent =
			multipartText === undefined ? (nativeContent as unknown[]).slice() : [];
		nextContent[outputIndex] = { ...output, text: part.text };
		const replacedKey = storedItemKey(match.item);
		if (replacedKey !== undefined) options.rewritten?.add(replacedKey);
		replaceNativeItem(envelope, match.itemIndex, {
			...match.item,
			content: nextContent,
		});
	}
}

/**
 * What the lifted-span strip needs to know about one stored message item, read
 * from the message as the host handed it over: the message's thinking texts by
 * position, and the spans each thinking block took in the item text.
 */
interface LiftedItemRecord {
	readonly thinking: readonly string[];
	readonly spans: ReadonlyMap<number, readonly LiftedSpan[]>;
	/**
	 * The message had no text block, so the item text was nothing but lifted
	 * reasoning (`matchLiftedReplyWithoutText`).
	 */
	readonly withoutText: boolean;
	/**
	 * Read by `matchLiftedSpanAcrossItems`: the item is removed, not written
	 * empty, once nothing of its text is left.
	 */
	readonly acrossItems?: true;
	/**
	 * Blocks of this item whose span runs over an item border, each with the
	 * keys (as `liftedItemKey`) of the other stored items that hold a piece of
	 * the same span.
	 */
	readonly crossings?: readonly {
		readonly ordinal: number;
		readonly others: readonly string[];
	}[];
	/**
	 * The pieces of the item text that text blocks without a signature took
	 * (`LiftedItemMatch.pieces`), each with the text its block held.
	 */
	readonly pieces?: LiftedItemMatch["pieces"];
	/**
	 * Set with `pieces`: the text of every text block of the message, all of
	 * which that reading binds to this item, without the label tagging puts in
	 * front. The end of the pass compares them with the blocks as they are
	 * then to find a visible edit the item has not taken yet.
	 */
	readonly texts?: readonly string[];
}

/**
 * Stored items whose text holds lifted reasoning, keyed by item id, phase and
 * text. A key that two messages share maps to null: neither can be told apart
 * at the end of the pass.
 */
export type PiLiftedSnapshot = ReadonlyMap<string, LiftedItemRecord | null>;

/** The lifted snapshot's key of a stored message item as it is now, if its text can be read. */
function storedItemKey(item: Record<string, unknown>): string | undefined {
	const text = Array.isArray(item.content)
		? concatenateOutputText(item.content)
		: undefined;
	return text === undefined ? undefined : liftedItemKey(item, text);
}

function liftedItemKey(item: Record<string, unknown>, text: string): string {
	return JSON.stringify([item.id, item.phase ?? null, text]);
}

function thinkingParts(content: readonly unknown[]): Record<string, unknown>[] {
	return content.filter(
		(block): block is Record<string, unknown> =>
			isRecord(block) && block.type === "thinking",
	);
}

/**
 * Record, before any lane of the pass edits the messages, every stored
 * message item whose text holds reasoning Oh My Pi lifted into a thinking
 * block (see `matchLiftedMessage`, `matchLiftedReplyWithoutText` for a
 * message with no text block, and `matchLiftedSpanAcrossItems` for a span
 * that runs over item borders, tried only when the first two do not read the
 * message). Only an assistant message with a Responses history payload and
 * either an unsigned thinking block with text or stored items the third
 * reading can read (`mayHoldSpanAcrossItems`) is read; every other message
 * costs one scan of its content and items. Keeps strings and offsets, never a
 * copy of a part.
 */
export function snapshotLiftedNativeItems(
	messages: readonly unknown[],
): PiLiftedSnapshot | undefined {
	let snapshot: Map<string, LiftedItemRecord | null> | undefined;
	for (const message of messages) {
		if (
			!isRecord(message) ||
			message.role !== "assistant" ||
			!Array.isArray(message.content)
		)
			continue;
		const payload = message.providerPayload;
		if (
			!isRecord(payload) ||
			payload.type !== "openaiResponsesHistory" ||
			!Array.isArray(payload.items)
		)
			continue;
		const unsignedText = message.content.some(
			(block) =>
				isUnsignedThinking(block) &&
				(block as { thinking: string }).thinking.length > 0,
		);
		const storedItems: readonly unknown[] = payload.items;
		const acrossPossible = mayHoldSpanAcrossItems(storedItems);
		if (!unsignedText && !acrossPossible) continue;
		const matches = matchLiftedMessage(
			message.content,
			storedItems,
			hookProvider(message),
		);
		const reply = matches
			? undefined
			: matchLiftedReplyWithoutText(message.content, storedItems);
		// `matchLiftedMessage` binds only the items its text blocks name; a
		// reply with a message item no text block names is not read by it (the
		// request check refuses such an item), so the third reading is tried.
		const unbound =
			matches !== undefined &&
			storedItems.filter((item) => isRecord(item) && item.type === "message")
				.length > matches.length;
		const across =
			(matches && !unbound) || reply || !acrossPossible
				? undefined
				: matchLiftedSpanAcrossItems(message.content, storedItems);
		if (!matches && !reply && !across) continue;
		let thinking: string[] | undefined;
		const texts = matches?.some((match) => match.pieces)
			? textBlockTexts(message.content)
			: undefined;
		for (const match of across?.matches ??
			matches ?? [reply as LiftedItemMatch]) {
			// An item with no span equals its text blocks: nothing to take out.
			if (match.spans.size === 0) continue;
			thinking ??= thinkingParts(message.content).map((block) =>
				typeof block.thinking === "string" ? block.thinking : "",
			);
			const key = liftedItemKey(
				payload.items[match.itemIndex] as Record<string, unknown>,
				match.itemText,
			);
			const crossings = across?.crossings.flatMap((pieces) =>
				pieces
					.filter((piece) => piece.itemIndex === match.itemIndex)
					.map((piece) => ({
						ordinal: piece.ordinal,
						others: pieces
							.filter((other) => other.itemIndex !== match.itemIndex)
							.map((other) =>
								liftedItemKey(
									storedItems[other.itemIndex] as Record<string, unknown>,
									across.matches.find(
										(entry) => entry.itemIndex === other.itemIndex,
									)?.itemText ?? "",
								),
							),
					})),
			);
			snapshot ??= new Map();
			snapshot.set(
				key,
				snapshot.has(key)
					? null
					: {
							thinking,
							spans: match.spans,
							withoutText: !matches && !across,
							...(match.pieces
								? { pieces: match.pieces, ...(texts ? { texts } : {}) }
								: {}),
							...(across
								? {
										acrossItems: true as const,
										...(crossings?.length ? { crossings } : {}),
									}
								: {}),
						},
			);
		}
	}
	return snapshot;
}

/** What `stripEmptiedLiftedSpans` did on one pass. */
export interface PiLiftedStripOutcome {
	/** Stored items whose prepared copy lost spans (or, with nothing left, was removed). */
	items: number;
	/** Spans taken out, tags included. */
	spans: number;
	/** Recorded items left as they are because their blocks could not be paired. */
	skipped: number;
}

/**
 * Take the spans of every lifted thinking block Magic Context emptied or
 * removed in this pass out of the prepared copy of its stored item, so a warm
 * request no longer sends reasoning the prepared message does not hold.
 *
 * Runs once at the end of the pass, after every lane that empties thinking
 * (reasoning clearing empties it in place) or removes thinking parts (the
 * binding-mismatch strips), and before the request the check compares
 * against is taken from these messages. An item is found by id, phase and its
 * unchanged text; an item another lane already rewrote (a drop) no longer
 * matches and is left alone. Its message's thinking parts pair with the
 * recorded ones by position: with the same count each one must still hold its
 * original text or be empty, and with none left all were removed. Any other
 * shape is left untouched and counted in `skipped`. A pass that empties
 * nothing and edits no visible text leaves every item byte for byte as it is,
 * and replaying the same decisions on a later pass gives the same bytes.
 *
 * `rewrittenItems` holds the keys (as the snapshot keys an item) of the
 * stored items `rewriteNativeAssistantTexts` replaced on this pass, as they
 * were before. A span read by `matchLiftedSpanAcrossItems` that runs over item
 * borders leaves every item it still stands in when one of its other items is
 * among them. The key identifies the original item even when the transform
 * replaces the item object. Labels are mirrored afterwards, so they do not
 * count as rewritten text for the purpose of removing spans.
 */
export function stripEmptiedLiftedSpans(
	messages: readonly unknown[],
	snapshot: PiLiftedSnapshot | undefined,
	rewrittenItems?: ReadonlySet<string>,
): PiLiftedStripOutcome {
	const outcome: PiLiftedStripOutcome = { items: 0, spans: 0, skipped: 0 };
	if (!snapshot?.size) return outcome;
	// A key that two messages share is ambiguous (null in the snapshot) and
	// never counts as rewritten.
	const wasRewritten = (key: string) =>
		rewrittenItems?.has(key) === true && Boolean(snapshot.get(key));
	for (const message of messages) {
		const envelope = getNativeEnvelope(message);
		if (
			!envelope ||
			envelope.message.role !== "assistant" ||
			!Array.isArray(envelope.message.content)
		)
			continue;
		const content = envelope.message.content;
		let thinking: Record<string, unknown>[] | undefined;
		for (let itemIndex = 0; itemIndex < envelope.items.length; itemIndex++) {
			const item = envelope.items[itemIndex];
			if (
				!isRecord(item) ||
				item.type !== "message" ||
				item.role !== "assistant" ||
				!Array.isArray(item.content) ||
				item.content.length === 0
			)
				continue;
			const text = concatenateOutputText(item.content);
			if (text === undefined) continue;
			const key = liftedItemKey(item, text);
			if (!snapshot.has(key)) continue;
			const record = snapshot.get(key);
			if (!record) {
				outcome.skipped++;
				continue;
			}
			thinking ??= thinkingParts(content);
			const current = thinking;
			let emptied: number[];
			if (current.length === 0) emptied = [...record.spans.keys()];
			else if (
				current.length === record.thinking.length &&
				current.every(
					(block, index) =>
						block.thinking === record.thinking[index] || block.thinking === "",
				)
			)
				emptied = [...record.spans.keys()].filter(
					(ordinal) => current[ordinal].thinking === "",
				);
			else {
				outcome.skipped++;
				continue;
			}
			// A span that runs over item borders is one unit. When this pass
			// rewrote another item that holds a piece of it (a drop placeholder or
			// compressed text written over that item's whole text, which takes the
			// piece in that item with it), the pieces in this item leave too, so no
			// part of the span is sent as if it were still the reply's.
			for (const crossing of record.crossings ?? [])
				if (
					!emptied.includes(crossing.ordinal) &&
					crossing.others.some(wasRewritten)
				)
					emptied.push(crossing.ordinal);
			// An item read through the hook's cleanup whose visible text changed
			// in this pass (a drop placeholder, compressed text) and that the
			// commit-time rebuild (`rebuildHookRewrittenItem`) left alone: it reads
			// the message as it stood before the pass's text edits, and when
			// reasoning clearing already emptied the thinking blocks there (it
			// empties them in place) the message no longer reads. The recorded
			// pieces would put the old visible text back, so the item becomes the
			// blocks' current texts instead, as the rebuild would have written it,
			// and every span leaves with the old text. With a text block added or
			// lost the blocks cannot be paired, and the item is left as it is for
			// the request check to refuse.
			if (record.texts) {
				const recorded = record.texts;
				const now = textBlockTexts(content);
				if (!now || now.length !== recorded.length) {
					outcome.skipped++;
					continue;
				}
				if (now.some((value, index) => value !== recorded[index])) {
					writeBlockTextsIntoItem(envelope, itemIndex, now);
					outcome.items++;
					for (const taken of record.spans.values())
						outcome.spans += taken.length;
					continue;
				}
			}
			if (emptied.length === 0) continue;
			// What leaves the text: the emptied spans, and for text blocks the
			// host's hook rewrote, the tag notation and white space the hook took
			// out of them: each such piece becomes the text its block holds, as
			// the host itself stores a rewritten reply whose blocks it can pair
			// with the stored text. Without spans between them, the pieces would
			// have no boundary the request check could tell.
			const spanCount = emptied.reduce(
				(count, ordinal) => count + (record.spans.get(ordinal)?.length ?? 0),
				0,
			);
			const cuts = [
				...emptied.flatMap((ordinal) =>
					(record.spans.get(ordinal) ?? []).map((span) => ({ span, text: "" })),
				),
				...(record.pieces ?? []),
			].sort((a, b) => a.span[0] - b.span[0]);
			let next = "";
			let at = 0;
			for (const { span, text: kept } of cuts) {
				next += text.slice(at, span[0]) + kept;
				at = span[1];
			}
			next += text.slice(at);
			if (next.length === 0 && (record.withoutText || record.acrossItems)) {
				// Nothing of a message with no text block is left once its lifted
				// reasoning is gone. Remove the item instead of writing an empty
				// text: the host then sends `[reasoning, call]`, which is what it
				// stores and sends for its own replies that only call a tool, on
				// every version. Oh My Pi 17.1.7 would send an empty output_text as
				// an empty assistant message (18.2.1 and later drop it in
				// `dropEmptyAssistantMessagesForReplay`, pi-ai utils.ts). Only an empty
				// remainder removes it: reasoning clearing empties every thinking
				// block of a message at once (`clearOldReasoningPi`), and a partly
				// emptied item keeps its other spans through the write below. The
				// same holds for an item that held only pieces of a span running
				// over item borders.
				removeNativeItem(envelope, itemIndex);
				// Step back so the item that moved into this index is read next.
				itemIndex--;
				outcome.items++;
				outcome.spans += spanCount;
				continue;
			}
			// Every part is an output_text (concatenateOutputText checked it); the
			// host joins them without separators, so one part with the joined
			// text replays the same way.
			const first = item.content[0] as Record<string, unknown>;
			replaceNativeItem(envelope, itemIndex, {
				...item,
				content: [{ ...first, text: next }],
			});
			outcome.items++;
			outcome.spans += spanCount;
		}
	}
	return outcome;
}

function hasRedactedThinkingContent(message: Record<string, unknown>): boolean {
	if (!Array.isArray(message.content)) return false;
	for (const part of message.content) {
		if (isRecord(part) && part.type === "thinking" && part.redacted === true)
			return true;
	}
	return false;
}

export function canClearNativeReasoning(model: unknown): boolean {
	if (
		!isRecord(model) ||
		model.api !== "openai-codex-responses" ||
		!isRecord(model.compat)
	) {
		return false;
	}
	const compat = model.compat;
	if (
		compat.requiresReasoningContentForAllAssistantTurns !== false ||
		compat.requiresReasoningContentForToolCalls !== false
	) {
		return false;
	}
	if (compat.whenThinking == null) return true;
	return (
		isRecord(compat.whenThinking) &&
		compat.whenThinking.requiresReasoningContentForAllAssistantTurns ===
			false &&
		compat.whenThinking.requiresReasoningContentForToolCalls === false
	);
}

export function clearNativeReasoning(
	message: unknown,
	allowed: boolean,
): "not-native" | "cleared" | "preserved" {
	const envelope = getNativeEnvelope(message);
	if (!envelope) return "not-native";
	if (hasRedactedThinkingContent(envelope.message)) return "preserved";

	let reasoningCount = 0;
	let hasComputerCall = false;
	for (const item of envelope.items) {
		if (!isRecord(item)) continue;
		if (item.type === "computer_call") {
			hasComputerCall = true;
			continue;
		}
		if (item.type !== "reasoning") continue;

		reasoningCount += 1;
		if (
			typeof item.encrypted_content !== "string" ||
			item.encrypted_content.length === 0 ||
			(item.content !== undefined &&
				(!Array.isArray(item.content) || item.content.length > 0))
		) {
			return "preserved";
		}
	}

	if (reasoningCount === 0) return "not-native";
	if (!allowed || envelope.payload.dt !== true || hasComputerCall) {
		return "preserved";
	}

	const items = envelope.items.filter(
		(item) => !isRecord(item) || item.type !== "reasoning",
	);
	envelope.message.providerPayload = { ...envelope.payload, items };
	return "cleared";
}

/** Remove the captured invocation alongside its normalized toolCall, never unrelated native items. */
export function removeNativeToolCall(
	message: unknown,
	toolCallId: string,
): void {
	const envelope = getNativeEnvelope(message);
	const identity = parseToolCallId(toolCallId);
	if (!envelope || !identity) return;
	const match = findNativeToolCall(envelope.items, identity);
	if (!match) return;
	envelope.message.providerPayload = {
		...envelope.payload,
		items: envelope.items.filter((_, index) => index !== match.index),
	};
}

export function canRemoveNativeToolCall(
	message: unknown,
	toolCallId: string,
): boolean {
	const envelope = getNativeEnvelope(message);
	if (!envelope) return !isRecord(message) || message.providerPayload == null;
	const identity = parseToolCallId(toolCallId);
	return (
		identity !== undefined &&
		findNativeToolCall(envelope.items, identity) !== undefined
	);
}

/** Durable input-lane decision: this complete arc was authorized for removal on a busting pass. */
export const NATIVE_TOOL_REMOVAL_MARKER =
	'{"__magic_context_remove_tool_arc__":true}';
