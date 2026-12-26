import {
	type LiftedItemMatch,
	matchLiftedMessage,
	matchLiftedReplyWithoutText,
	matchLiftedSpanAcrossItems,
} from "./lifted-reasoning-pi";
import {
	hookCleanedTextMatchesBlock,
	isPiDropPlaceholder,
	nativeTextMatchesBlock,
} from "./native-replay-pi";
import { piOmitsTruncatedAssistant } from "./pi-dispatch-assistant-history";
import type { PiChatHistoryModel } from "./pi-dispatch-chat-history";
import { piEncodeGlyphText, piHoldsIcon } from "./pi-dispatch-glyph";
import type { PiDispatchHost } from "./pi-dispatch-structure";
import {
	concatenateOutputText,
	isPiResponsesTextPhase,
	MAX_TEXT_UNITS,
	type PiResponsesTextPhase,
} from "./pi-responses-output-text";

function object(value: unknown): Record<string, unknown> | undefined {
	return value && typeof value === "object" && !Array.isArray(value)
		? (value as Record<string, unknown>)
		: undefined;
}

function wellFormed(text: string): string {
	return text.replace(
		/[\uD800-\uDBFF](?![\uDC00-\uDFFF])|(?<![\uD800-\uDBFF])[\uDC00-\uDFFF]/g,
		"\uFFFD",
	);
}

function readablePhase(
	phase: unknown,
): phase is PiResponsesTextPhase | null | undefined {
	return phase === undefined || phase === null || isPiResponsesTextPhase(phase);
}

function textIdentity(
	text: string,
	phase: PiResponsesTextPhase | null | undefined,
): string {
	return JSON.stringify([text, phase ?? null]);
}

function signaturePhase(block: Record<string, unknown>): unknown {
	try {
		if (typeof block.textSignature === "string") {
			const signature = object(JSON.parse(block.textSignature));
			if (signature?.v === 1 && typeof signature.id === "string")
				return signature.phase;
		}
	} catch {}
	return undefined;
}

function demotedThinking(
	text: string,
	model: PiChatHistoryModel,
): string | undefined {
	// Oh My Pi wraps earlier reasoning with the target model's thinking delimiters,
	// not the source model's. Keep the supported catalog subset explicit; for
	// unknown delimiters require the managed-head opener without comparing rows.
	// pi-ai/src/dialect/demotion.ts:33-39; pi-catalog/src/identity/dialect.ts:18-41
	// (OMP 18.10.4 and 18.11.0).
	const id = model.id?.toLowerCase() ?? "";
	if (/^(?:[^/]+\/)?muse-spark-1\.3(?:-|$)/u.test(id))
		return `<thinking>\n${wellFormed(text)}\n</thinking>`;
	if (/^(?:[^/]+\/)?(?:gpt-|o[134](?:-|$)|chatgpt-|codex-)/u.test(id))
		return `<think>\n${wellFormed(text)}\n</think>`;
	return undefined;
}

export type PiResponsesTextChoices = ReadonlyMap<number, readonly string[]>;

export interface PiResponsesTextAlternatives {
	fallback?: readonly string[];
	cold?: readonly string[];
	primaryChoices?: PiResponsesTextChoices;
	rebuiltChoices?: PiResponsesTextChoices;
	unreadablePhase?: true;
}

function unreadablePhase(
	alternatives: PiResponsesTextAlternatives | undefined,
): undefined {
	if (alternatives) alternatives.unreadablePhase = true;
	return undefined;
}

/** Cold replay is safe only for plaintext reasoning with no surviving server state. */
export function piResponsesColdReplayable(items: unknown[]): boolean {
	let reasoning = false;
	for (const value of items) {
		const item = object(value);
		if (typeof item?.encrypted_content === "string") return false;
		if (item?.type !== "reasoning") continue;
		if (
			!Array.isArray(item.content) ||
			!item.content.some((part) => object(part)?.type === "reasoning_text")
		)
			return false;
		reasoning = true;
	}
	// The supported native items below lose their top-level IDs in OMP's
	// sanitizer; computer items, whose IDs can survive, are not admitted here.
	return reasoning;
}

/** A reply's blocks and stored items with their texts in one form, so that they can be compared. */
interface StoredReading {
	content: readonly unknown[];
	items: readonly unknown[];
	/** Set when the stored items were read as the reply's blocks. */
	bound?: true;
	/** The first prepared text block bound to each native item. */
	labels?: Map<number, string>;
}

const RESPONSE_LABEL = /^§[1-9]\d*§ /u;

function blockLabel(block: unknown): string | undefined {
	const text = object(block)?.text;
	return typeof text === "string" &&
		/\S/u.test(text.replace(RESPONSE_LABEL, ""))
		? RESPONSE_LABEL.exec(text)?.[0]
		: undefined;
}

/** Remove a prefix for binding only, never from the text compared on the wire. */
function unlabelNativeItems(items: readonly unknown[]) {
	const removed = new Map<number, string>();
	const stripped = items.map((value, index) => {
		const item = object(value);
		if (
			item?.type !== "message" ||
			item.role !== "assistant" ||
			!Array.isArray(item.content)
		)
			return value;
		const first = item.content.findIndex(
			(part) => object(part)?.type === "output_text",
		);
		const part = object(item.content[first]);
		if (typeof part?.text !== "string") return value;
		const prefix = RESPONSE_LABEL.exec(part.text)?.[0];
		if (!prefix) return value;
		removed.set(index, prefix);
		const content = item.content.slice();
		content[first] = { ...part, text: part.text.slice(prefix.length) };
		return { ...item, content };
	});
	return { stripped, removed };
}

/**
 * Oh My Pi rewrites the icons in a reply's text blocks (pi-dispatch-glyph.ts),
 * but not in the stored items it replays. A stored item holds the tokens when
 * the model wrote them, and the icons themselves when the reply is older than
 * the rewriting, or when the host or this plugin wrote the block's text into
 * the item, as both do after a change to the block. This plugin does that for
 * one item at a time, so a reply can have items of both kinds.
 *
 * `message` has its text blocks rewritten already, when the host does that for
 * this model. The first reading takes everything as it is, which fits nearly
 * every reply. The other two rewrite the stored texts that are not, and so make
 * them equal to the block exactly when they were equal before. An icon tells
 * such a text apart. Without one, text that only looks like a token is the same
 * in both kinds, so the last reading takes all texts for the kind without
 * tokens. Thinking is never rewritten and is read like the item it comes from.
 */
function* storedReadings(
	message: Record<string, unknown>,
): Generator<StoredReading> {
	const items = object(message.providerPayload)?.items;
	const content = message.content;
	if (!Array.isArray(items) || !Array.isArray(content)) return;
	yield { content, items };
	const read = (rewritten: (text: string) => string): StoredReading => ({
		content: content.map((value) => {
			const block = object(value);
			return block?.type === "thinking" && typeof block.thinking === "string"
				? { ...block, thinking: rewritten(block.thinking) }
				: value;
		}),
		items: items.map((value) => {
			const item = object(value);
			if (item?.type !== "message" || !Array.isArray(item.content))
				return value;
			return {
				...item,
				content: item.content.map((value) => {
					const part = object(value);
					return typeof part?.text === "string"
						? { ...part, text: rewritten(part.text) }
						: value;
				}),
			};
		}),
	});
	yield read((text) => (piHoldsIcon(text) ? piEncodeGlyphText(text) : text));
	yield read(piEncodeGlyphText);
}

/**
 * Capture ordered [text, phase] pairs as JSON strings for OpenAI Responses replay.
 * Cached provider items must bind to signed prepared blocks, except for OMP's
 * narrowly recognized unsigned hook rewrite. Other edits require prepared text.
 */
export function piResponsesAssistantTexts(
	value: unknown,
	model: PiChatHistoryModel | undefined,
	host?: PiDispatchHost,
	alternatives?: PiResponsesTextAlternatives,
): readonly string[] | undefined {
	const message = object(value);
	if (!message) return undefined;
	for (const reading of storedReadings(message)) {
		const found: PiResponsesTextAlternatives = {};
		const texts = readAssistantTexts(message, model, host, found, reading);
		if (reading.bound) {
			if (alternatives) Object.assign(alternatives, found);
			return texts;
		}
		if (host !== "omp") continue;
		const { stripped, removed } = unlabelNativeItems(reading.items);
		if (removed.size === 0) continue;
		const without: StoredReading = {
			content: reading.content,
			items: stripped,
			labels: new Map(),
		};
		const relabelled: PiResponsesTextAlternatives = {};
		const labelled = readAssistantTexts(
			message,
			model,
			host,
			relabelled,
			without,
		);
		if (
			!without.bound ||
			[...removed].some(
				([index, label]) => without.labels?.get(index) !== label,
			)
		)
			continue;
		if (alternatives) Object.assign(alternatives, relabelled);
		return labelled;
	}
	return readAssistantTexts(message, model, host, alternatives);
}

/** Bind the already edited native items to the prepared blocks before mirroring labels. */
export function piResponsesNativeBlockLabels(
	message: Record<string, unknown>,
): ReadonlyMap<number, string> | undefined {
	if (
		typeof message.api !== "string" ||
		typeof message.model !== "string" ||
		typeof message.provider !== "string"
	)
		return undefined;
	const model = {
		api: message.api,
		id: message.model,
		provider: message.provider,
	};
	for (const reading of storedReadings(message)) {
		reading.labels = new Map();
		readAssistantTexts(message, model, "omp", undefined, reading);
		if (reading.bound) return reading.labels;
		// A model may have copied a different leading number. It is not a wire
		// alternative; the prepared copy replaces it with the block's own label.
		const { stripped, removed } = unlabelNativeItems(reading.items);
		if (removed.size === 0) continue;
		const without: StoredReading = {
			content: reading.content,
			items: stripped,
			labels: new Map(),
		};
		readAssistantTexts(message, model, "omp", undefined, without);
		if (
			without.bound &&
			[...removed.keys()].every((index) => without.labels?.has(index))
		)
			return without.labels;
	}
}

function readAssistantTexts(
	message: Record<string, unknown>,
	model: PiChatHistoryModel | undefined,
	host?: PiDispatchHost,
	alternatives?: PiResponsesTextAlternatives,
	reading?: StoredReading,
): readonly string[] | undefined {
	if (!Array.isArray(message.content)) return undefined;
	if (piOmitsTruncatedAssistant(message)) return [];
	const texts: string[] = [];
	let typedChoices: Map<number, readonly string[]> | undefined;
	const blocks: Record<string, unknown>[] = [];
	const sameModel =
		model !== undefined &&
		typeof model.api === "string" &&
		typeof model.id === "string" &&
		typeof model.provider === "string" &&
		message.api === model.api &&
		message.model === model.id &&
		message.provider === model.provider;
	let units = 0;
	for (const value of message.content) {
		const block = object(value);
		if (block?.type === "toolCall") continue;
		// Thinking from this exact API/provider/model becomes a reasoning item or
		// vanishes. Other thinking becomes visible text with the target's delimiters.
		// OMP can also replay a full trace natively when its catalog identifies both
		// deployments as the same portable model; leave that catalog-dependent case
		// unmodeled rather than asserting it contributes visible text.
		// transform-messages.ts:1036-1086; openai-shared.ts:2478-2531 (both versions).
		if (block?.type === "thinking") {
			if (sameModel) continue;
			if (typeof block.thinking !== "string" || !model) return undefined;
			if (!block.thinking.trim()) continue;
			const compat = object(model.compat);
			if (
				block.summary === false &&
				(compat?.requiresReasoningContentForToolCalls === true ||
					compat?.requiresReasoningContentForAllAssistantTurns === true)
			)
				return undefined;
			const text = demotedThinking(block.thinking, model);
			if (text === undefined) return undefined;
			units += text.length;
			if (units > MAX_TEXT_UNITS) return undefined;
			texts.push(textIdentity(text, undefined));
			continue;
		}
		// Oh My Pi's transformMessages drops these blocks for every Responses
		// target before it encodes a turn, so they add no row and no text: an
		// assistant image, an Anthropic server-tool block, a server-side fallback
		// marker, and redacted thinking from any other model. It keeps redacted
		// thinking from the target model itself, so that block stays unmodeled.
		// The rule is the same in every pinned version: transform-messages.ts
		// 17.1.7:721-775, 18.8.9:928-982, 18.11.3:1109-1159,
		// 18.12.3-18.13.2:1138-1188, 18.18.0-18.18.1:1200-1250.
		if (
			host === "omp" &&
			(block?.type === "image" ||
				block?.type === "anthropicServerTool" ||
				block?.type === "fallback" ||
				(block?.type === "redactedThinking" && !sameModel))
		)
			continue;
		if (block?.type !== "text" || typeof block.text !== "string")
			return undefined;
		units += block.text.length;
		if (units > MAX_TEXT_UNITS) return undefined;
		const text = wellFormed(block.text);
		const phase = sameModel ? signaturePhase(block) : undefined;
		if (!readablePhase(phase)) return unreadablePhase(alternatives);
		// Oh My Pi before 18.22.1 parses a v1 signature's id but omits the
		// partial_answer phase when rebuilding the text. Native replay retains it.
		// We do not know the host version here: accept both exact typed pairs
		// for this phase only, never a phase-less copy of a different text.
		if (alternatives && host === "omp" && phase === "partial_answer") {
			typedChoices ??= new Map();
			typedChoices.set(texts.length, [textIdentity(text, undefined)]);
		}
		texts.push(textIdentity(text, phase));
		blocks.push(block);
	}
	if (alternatives && typedChoices) alternatives.primaryChoices = typedChoices;
	// Oh My Pi emits each text block as an output_text item and keeps commentary,
	// so collapsing role rows must retain every block rather than just the first.
	// @oh-my-pi/pi-ai/src/providers/openai-shared.ts:2503-2531 (18.10.4).
	const payload = object(message.providerPayload);
	if (
		message.api !== model?.api ||
		typeof model?.id !== "string" ||
		typeof model?.provider !== "string" ||
		message.model !== model?.id ||
		(payload?.provider ?? message.provider) !== model?.provider ||
		payload?.type !== "openaiResponsesHistory" ||
		payload.dt !== true ||
		!Array.isArray(payload.items)
	)
		return texts;
	// Oh My Pi never replays a turn whose stored items hold no visible output
	// (only reasoning and white-space messages), whether the request replays
	// stored items (warm) or rebuilds turns from their blocks (cold): its replay
	// sanitizer returns nothing for such a hidden-empty turn, and the turn is
	// rebuilt from its blocks through a fallback sanitizer that drops every
	// message without visible text. Codex does the same. The rule is the same
	// in every version read: pi-ai utils.ts
	// sanitizeOpenAIResponsesAssistantHistoryItemsForReplay and
	// sanitizeOpenAIResponsesAssistantFallbackItemsForReplay, used by
	// buildResponsesInput in openai-shared.ts (17.1.7 :1679-1740, 18.2.6
	// :2058-2128, 18.19.0 :2370-2475, 19.4.3 :2502-2609). Another model
	// receives the rebuilt white-space message and never reaches this point.
	// Empty output_text parts need not bind one-to-one to prepared blocks:
	// neither representation produces a visible row. Include demoted thinking in
	// the visible check so reasoning converted into text is not treated as blank.
	if (
		host === "omp" &&
		[
			"openai-responses",
			"azure-openai-responses",
			"openai-codex-responses",
		].includes(model.api ?? "") &&
		texts.every((text) => !/\S/u.test(JSON.parse(text)[0])) &&
		payload.items.every((value) => {
			const item = object(value);
			return (
				item?.type === "reasoning" ||
				(item?.type === "message" &&
					item.role === "assistant" &&
					Array.isArray(item.content) &&
					item.content.every((value) => {
						const part = object(value);
						return (
							part?.type === "output_text" &&
							typeof part.text === "string" &&
							!/\S/u.test(part.text)
						);
					}))
			);
		})
	)
		return [];
	// Matching API/model/provider selects cached wire items instead of converting
	// the prepared blocks. The cache's dt flag marks items to append; without it,
	// replay replaces all preceding input. Allow only append-only text whose v1
	// signature binds the cached item ID and phase to the prepared block, and whose
	// text differs at most by our leading ordinal label. OMP's unsigned rewrite
	// exception below requires the hook's exact cleanup relation instead.
	// openai-shared.ts:2204-2260; utils.ts:653-663 (18.10.4).
	//
	// A real Codex turn stores every native output item it produced, so the cache
	// normally holds reasoning and function_call items around its messages. OMP
	// replays those items as they are: reasoning never reaches a text row, and the
	// dispatch comparator checks function_call IDs against the prepared calls.
	// Only assistant message items carry text. OMP drops a whitespace-only one
	// when the cache has other output; it still has to bind to a prepared block.
	// openai-codex-responses.ts:3272-3275, 5068-5101; utils.ts:352-420 (18.11.3,
	// unchanged from 18.10.4 and 18.11.1).
	const replay: string[] = [];
	let bound = 0;
	let output = false;
	const allowUnsigned =
		host === "omp" &&
		message.role === "assistant" &&
		[
			"openai-responses",
			"azure-openai-responses",
			"openai-codex-responses",
		].includes(model?.api ?? "");
	let unsigned = false;
	// Set when a stored item stands for several prepared text blocks, so the
	// rebuilt forms differ from the native one in their number of rows.
	let severalBlocks = false;
	let lifted: readonly LiftedItemMatch[] | undefined | null = null;
	let liftedReply: LiftedItemMatch | undefined | null = null;
	// Set when the stored text is read as lifted reasoning of a message with no
	// text block: only a warm request sends it.
	let liftedOnly = false;
	// Set when a white-space-only text block's stored item was left out of the
	// native replay below.
	let blankSkipped = false;
	let nativeChoices: Map<number, readonly string[]> | undefined;
	let rebuiltChoices: Map<number, readonly string[]> | undefined;
	const storedItems: unknown[] = payload.items;
	// What is compared, and by its position the text the host sends.
	const readContent = reading?.content ?? message.content;
	const readItems = reading?.items ?? storedItems;
	const sentText = (itemIndex: number) =>
		wellFormed(
			concatenateOutputText(
				object(storedItems[itemIndex])?.content as unknown[],
			) ?? "",
		);
	// A model that opened an inline reasoning tag in one stored message item
	// and did not close it there: Oh My Pi keeps the span open into the next
	// item and may append a provider summary to the open block, so neither
	// reading above can bind the items (see `matchLiftedSpanAcrossItems`).
	// Tried only where the loop below gives up on an item, so a reply either
	// reading accepts never gets here. A warm request sends every stored
	// message item; a cold one rebuilds the visible blocks only. That is the
	// same pair of whole-request plans as a reply with no text block.
	const acrossItems = (): readonly string[] | undefined => {
		if (!allowUnsigned) return undefined;
		const spans = matchLiftedSpanAcrossItems(readContent, readItems);
		if (!spans) return undefined;
		const rows: string[] = [];
		reading?.labels?.clear();
		for (const match of spans.matches) {
			const itemPhase = object(storedItems[match.itemIndex])?.phase;
			if (!readablePhase(itemPhase)) return undefined;
			rows.push(textIdentity(sentText(match.itemIndex), itemPhase));
			const label = blockLabel(readContent[match.textBlocks[0]]);
			if (label) reading?.labels?.set(match.itemIndex, label);
		}
		if (alternatives) {
			alternatives.primaryChoices = undefined;
			alternatives.rebuiltChoices = typedChoices;
			alternatives.fallback = texts;
			alternatives.cold = piResponsesColdReplayable(storedItems) ? rows : texts;
		}
		if (reading) reading.bound = true;
		return rows;
	};
	for (let itemIndex = 0; itemIndex < readItems.length; itemIndex++) {
		const item = object(readItems[itemIndex]);
		if (item?.type === "reasoning") continue;
		if (item?.type === "function_call" || item?.type === "custom_tool_call") {
			output = true;
			continue;
		}
		// Oh My Pi replays every native item it keeps, and the turn comparison
		// cannot read any other kind (a generated image's image_generation_call,
		// a hosted web_search_call). Leave such a turn unmodeled, which skips the
		// comparison for the request; the native-drop check at dispatch still
		// covers its dropped parts.
		if (item?.type !== "message") return undefined;
		if (item.role !== "assistant") return texts;
		const phase = item.phase;
		if (!readablePhase(phase)) return unreadablePhase(alternatives);
		if (!Array.isArray(item.content)) return texts;
		if (item.content.length === 0) continue;
		const text = concatenateOutputText(item.content);
		// A model that writes its reasoning inline and then calls a tool with
		// nothing visible in between leaves a message with no text block at all,
		// while the stored reply keeps a message item with the original text
		// (`<think>R</think>`), which every warm request sends. Accept that text
		// only as the message's lifted reasoning written back out (see
		// `matchLiftedReplyWithoutText`). A cold rebuild sends no text for it,
		// which the fallback plan below keeps.
		if (blocks.length === 0) {
			if (!allowUnsigned || text === undefined) return texts;
			if (liftedReply === null)
				liftedReply = matchLiftedReplyWithoutText(readContent, readItems);
			if (!liftedReply) return acrossItems() ?? texts;
			liftedOnly = true;
			output = true;
			replay.push(textIdentity(sentText(itemIndex), phase));
			continue;
		}
		const block = blocks[bound];
		// No text block left for this item: an earlier item took them all, as
		// when visible text and an inline reasoning tag that is not closed yet
		// share the first item and the next item holds only the rest of that
		// reasoning.
		if (!block || text === undefined) return acrossItems() ?? texts;
		let signature: Record<string, unknown> | undefined;
		try {
			if (typeof block.textSignature === "string")
				signature = object(JSON.parse(block.textSignature));
		} catch {
			return texts;
		}
		const identityMatches =
			signature?.v === 1 &&
			typeof signature.id === "string" &&
			item.id === signature.id &&
			item.phase === signature.phase;
		let signed =
			identityMatches && nativeTextMatchesBlock(text, block.text as string);
		// Oh My Pi lifts reasoning the model wrote inline in its reply into a
		// thinking block of its own, while the stored item keeps the original
		// text and a warm request sends it. Accept the stored text when it is
		// exactly this item's prepared blocks written back out (see
		// `matchLiftedMessage`); the blocks may be several text blocks signed
		// with this item's id. They are always blocks[bound] onward: the match
		// needs every text block signed and each id and phase to form one
		// contiguous run naming one item, and every earlier item consumed only
		// blocks carrying its own id and phase. A block with no signature at all
		// lost it to Oh My Pi's assistant-message hook; when the reading binds
		// such blocks to the one stored message item, the item stands for all
		// of them in the same way, and the turn offers the same two
		// whole-request plans as any unsigned block (the stored item replayed,
		// or the blocks rebuilt; see the end of this function).
		let blockCount = 1;
		const noSignature = !("textSignature" in block);
		if (!signed && (identityMatches || noSignature) && allowUnsigned) {
			if (lifted === null)
				lifted = matchLiftedMessage(
					readContent,
					readItems,
					typeof message.provider === "string" ? message.provider : undefined,
				);
			const match = lifted?.find((entry) => entry.itemIndex === itemIndex);
			// One unsigned block that holds no lifted span is left to the
			// single-block relation below (`hookCleanedTextMatchesBlock`), as before.
			if (
				match &&
				(identityMatches || match.textBlocks.length > 1 || match.spans.size > 0)
			) {
				signed = true;
				blockCount = match.textBlocks.length;
				if (match.pieces) unsigned = true;
			}
		}
		if (blockCount > 1) {
			bound += blockCount;
			severalBlocks = true;
			if (!/\S/u.test(text)) continue;
			output = true;
			const label = blockLabel(block);
			if (label) reading?.labels?.set(itemIndex, label);
			replay.push(textIdentity(sentText(itemIndex), phase));
			continue;
		}
		if (!signed) {
			// OMP removes the signature when its assistant-message hook rewrites
			// text, yet whenever native replay is warm it still sends the stored
			// native item with that item's phase; the signature does not decide
			// that. Accept the block only when the hook's own cleanup of the
			// native text equals it (see `hookCleanedTextMatchesBlock`), which
			// holds whether or not the host copied the cleaned text into the
			// native item. Unrelated visible edits must not inherit the native
			// text or phase.
			//
			// A dropped block is sent as the placeholder itself. When the native
			// item already carries those exact bytes, OMP replays them with the
			// item's own phase, so bind the block to that item. The hook's cleanup
			// cannot describe this pair: it would strip the placeholder's tag.
			const droppedPlaceholder =
				isPiDropPlaceholder(block.text as string) && text === block.text;
			if (
				!allowUnsigned ||
				"textSignature" in block ||
				(!droppedPlaceholder &&
					!hookCleanedTextMatchesBlock(text, block.text as string))
			)
				return acrossItems() ?? texts;
			unsigned = true;
		}
		const blockIndex = bound++;
		if (!/\S/u.test(text)) {
			blankSkipped ||= allowUnsigned;
			continue;
		}
		output = true;
		const label = blockLabel(block);
		if (label) reading?.labels?.set(itemIndex, label);
		// Phase belongs to the item, not its parts, and still distinguishes entries
		// with the same visible text.
		const native = textIdentity(sentText(itemIndex), phase);
		if (
			alternatives &&
			allowUnsigned &&
			sameModel &&
			signed &&
			signature !== undefined &&
			(signature.phase == null || isPiResponsesTextPhase(signature.phase))
		) {
			// The host replays a stored item only while it still holds the provider
			// session that produced it. After a model switch or in a freshly loaded
			// session it has none, and it rebuilds the message from the visible
			// block instead, even when the block carries a provider signature.
			// That form carries the exact prepared block, edits and label included,
			// so it cannot reintroduce an earlier version of the text.
			const rebuilt = texts[blockIndex];
			const omitted = typedChoices?.get(blockIndex) ?? [];
			const choices = [rebuilt, ...omitted].filter((pair) => pair !== native);
			if (choices.length) {
				nativeChoices ??= new Map();
				nativeChoices.set(replay.length, choices);
			}
			if (native !== rebuilt) {
				rebuiltChoices ??= new Map(typedChoices);
				rebuiltChoices.set(blockIndex, [native, ...omitted]);
			}
		}
		replay.push(native);
	}
	// Every prepared text block must own exactly one cached text, in order. With
	// no replayable output OMP converts the blocks instead, so keep their texts.
	if (!output || bound !== blocks.length) return texts;
	if (alternatives) {
		alternatives.primaryChoices = nativeChoices;
		alternatives.rebuiltChoices = rebuiltChoices ?? typedChoices;
	}
	// An unsigned turn offers two plans: the native replay (OMP's warm path) and
	// the block texts (what OMP sends when it converts the blocks instead). Both
	// are read from the message this pass prepared, its text blocks and the
	// native items in its providerPayload, so admitting either lets through no
	// bytes the pass did not prepare. The dispatch check picks one alternative
	// for the whole request and compares every row against it.
	//
	// That rests on one precondition: the pass itself decides the native item's
	// bytes. An edit it applies to a block (a drop placeholder, compression) or a
	// label decision is written into the paired native item as well (`rewriteNativeAssistantTexts`,
	// `preparePiNativeResponseTags`), so both alternatives carry the pass's
	// choice and a request still holding the stored native bytes is refused.
	//
	// A stored item that stands for several text blocks is replayed as one row
	// but rebuilt as one row per block, which per-row choices cannot express;
	// it offers the same two whole-request plans. So does a message with no
	// text block whose stored text is its lifted reasoning: replayed as one
	// row, rebuilt as none.
	//
	// A white-space-only text block beside other output (blank lines before a
	// tool call) is the same: Oh My Pi 18.2.1 and later drop its stored item
	// from a warm replay (`dropEmptyAssistantMessagesForReplay`, pi-ai
	// utils.ts), so the native plan has no row for it, while a cold rebuild
	// sends the block as a message item, which only the block texts hold.
	if (
		(unsigned || severalBlocks || liftedOnly || blankSkipped) &&
		alternatives
	) {
		alternatives.fallback = texts;
		alternatives.cold = piResponsesColdReplayable(payload.items)
			? replay
			: texts;
	}
	if (reading) reading.bound = true;
	return replay;
}

/** Keep every wire text item when adjacent assistant items share one role row. */
export function piResponsesWireTexts(
	value: unknown,
	phase?: unknown,
): readonly string[] | undefined {
	if (!readablePhase(phase)) return undefined;
	if (typeof value === "string") return [textIdentity(value, phase)];
	if (!Array.isArray(value)) return undefined;
	if (value.length === 0) return [];
	const text = concatenateOutputText(value);
	return text === undefined ? undefined : [textIdentity(text, phase)];
}
