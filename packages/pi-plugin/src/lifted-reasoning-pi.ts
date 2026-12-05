/**
 * Reasoning that Oh My Pi lifted out of a model's reply text.
 *
 * On every Responses provider that is not an official endpoint, Oh My Pi passes
 * the reply stream through a healer that moves reasoning the model wrote inline
 * (`<think>…</think>` and six other forms) into a thinking block of its own,
 * with no signature and no `summary`, and cuts the visible text around it into
 * text blocks that all carry the source item's id in their `textSignature`.
 * The stored Responses message item keeps the model's original text, and a
 * warm same-model request sends that stored text. Read from pi-ai
 * `utils/leaked-thinking-stream.ts` and `dialect/thinking.ts` (17.1.7 to
 * 19.4.3).
 *
 * `matchLiftedMessage` decides whether each stored item text is exactly its
 * prepared blocks written back out, and where every thinking block's spans sit
 * in it. The request check uses it to accept the stored text, and the native
 * replay stage uses the span positions to take an emptied block's reasoning
 * out of the stored item.
 *
 * `matchLiftedReplyWithoutText` does the same for a message with no text
 * block, whose stored item holds nothing but lifted reasoning.
 */

import { isRecord } from "@magic-context/core/shared/record-type-guard";

import { concatenateOutputText } from "./pi-responses-output-text";

/**
 * The host's inline reasoning forms, in the order its scanner tries them at a
 * position. Case-sensitive exact strings; nothing around them is trimmed.
 */
export const LIFTED_REASONING_TAGS: readonly {
	readonly open: string;
	readonly close: string;
}[] = [
	{ open: "<think>", close: "</think>" },
	{ open: "<thinking>", close: "</thinking>" },
	{ open: "<scratchpad>", close: "</scratchpad>" },
	{ open: "```thinking\n", close: "```" },
	{ open: "<|channel>thought\n", close: "<channel|>" },
	{
		open: "<|start|>assistant<|channel|>analysis<|message|>",
		close: "<|end|>",
	},
	{ open: "<|channel|>analysis<|message|>", close: "<|end|>" },
];

/**
 * From Oh My Pi 18.2.6 a `</think>` with no opening is recognised: it either
 * turns the message's only text so far into reasoning, or it is deleted from
 * the visible text.
 */
const BARE_CLOSE = "</think>";

/** The `§N§ ` label tagging puts in front of a text block; native replay never carries it. */
const TAG_LABEL = /^§\d+§ /u;

/**
 * A thinking block that may hold lifted reasoning: no signature, no `summary`
 * key and not redacted. The provider's own reasoning block carries a signature
 * in the live message and, from Oh My Pi 18.22, a `summary` key; a lifted block
 * has neither. After a restart the provider block can lose its signature (the
 * session file does not keep it), so on 17.1.7 and 18.2.6 it can still look
 * like this; `matchLiftedItem` lets such a block take nothing.
 */
export function isUnsignedThinking(block: unknown): boolean {
	return (
		isRecord(block) &&
		block.type === "thinking" &&
		typeof block.thinking === "string" &&
		block.redacted !== true &&
		block.thinkingSignature === undefined &&
		!("summary" in block)
	);
}

/** One block of an item in content order, as the matcher reads it. */
export type LiftedEntry =
	| { readonly kind: "text"; readonly text: string }
	| {
			readonly kind: "thinking";
			readonly text: string;
			/** Position among the message's thinking blocks. */
			readonly ordinal: number;
	  };

/** Start and end offsets in the item text of one span, its tags included. */
export type LiftedSpan = readonly [number, number];

function openingAt(text: string, position: number) {
	for (const tag of LIFTED_REASONING_TAGS)
		if (text.startsWith(tag.open, position)) return tag;
	return undefined;
}

/**
 * Read `itemText` as `entries` written back out, from start to end with
 * nothing left over. Returns the spans each thinking block took, keyed by its
 * ordinal, or undefined when the text does not match.
 *
 * - A text block consumes exactly its own text. A `</think>` that stands in
 *   the item text where the block does not have one is the host's deleted
 *   stray tag and is consumed with it.
 * - A thinking block takes nothing, or one or more spans in a row whose texts
 *   join to exactly its text. It takes spans only when the item text at this
 *   point starts with a listed opening and that span's text begins the
 *   block's text; it must then be consumed completely. A span runs from its
 *   opening to the first following occurrence of its closing; with no closing
 *   it runs to the end of the item text. An empty block takes nothing.
 * - A thinking block standing before every text block of the item, at the
 *   start of the item text, may instead be its text followed by `</think>`
 *   with no opening (the host's reading of a bare close as the end of
 *   prefilled reasoning).
 *
 * At every point there is one way to go on, so the result is deterministic.
 */
export function matchLiftedItem(
	itemText: string,
	entries: readonly LiftedEntry[],
): Map<number, LiftedSpan[]> | undefined {
	const spans = new Map<number, LiftedSpan[]>();
	let position = 0;
	let sawText = false;
	for (const entry of entries) {
		if (entry.kind === "text") {
			sawText = true;
			const text = entry.text;
			let offset = 0;
			for (;;) {
				if (
					itemText.startsWith(BARE_CLOSE, position) &&
					!text.startsWith(BARE_CLOSE, offset)
				) {
					position += BARE_CLOSE.length;
					continue;
				}
				if (offset === text.length) break;
				if (
					position >= itemText.length ||
					itemText.charCodeAt(position) !== text.charCodeAt(offset)
				)
					return undefined;
				position++;
				offset++;
			}
			continue;
		}
		const text = entry.text;
		if (text.length === 0) continue;
		const opening = openingAt(itemText, position);
		if (opening === undefined) {
			if (
				!sawText &&
				position === 0 &&
				itemText.startsWith(text + BARE_CLOSE, 0)
			) {
				const end = text.length + BARE_CLOSE.length;
				spans.set(entry.ordinal, [[0, end]]);
				position = end;
			}
			continue;
		}
		const taken: LiftedSpan[] = [];
		let joined = "";
		let tag: typeof opening | undefined = opening;
		while (tag !== undefined) {
			const start = position;
			const contentStart = start + tag.open.length;
			const close = itemText.indexOf(tag.close, contentStart);
			const content =
				close === -1
					? itemText.slice(contentStart)
					: itemText.slice(contentStart, close);
			if (!text.startsWith(joined + content)) {
				// The first span decides whether this block takes spans at all.
				if (taken.length === 0) break;
				return undefined;
			}
			joined += content;
			position = close === -1 ? itemText.length : close + tag.close.length;
			taken.push([start, position]);
			if (joined === text) break;
			tag = openingAt(itemText, position);
			if (tag === undefined) return undefined;
		}
		if (taken.length > 0) spans.set(entry.ordinal, taken);
	}
	return position === itemText.length ? spans : undefined;
}

/** A stored message item read as its prepared blocks written back out. */
export interface LiftedItemMatch {
	/** Index of the message item in `providerPayload.items`. */
	readonly itemIndex: number;
	/** Content indices of the item's text blocks, in order. */
	readonly textBlocks: readonly number[];
	/** Spans each thinking block took, keyed by its thinking ordinal. */
	readonly spans: ReadonlyMap<number, readonly LiftedSpan[]>;
	/** The stored item text the spans index into. */
	readonly itemText: string;
}

type TextRun = {
	id: string;
	phase: unknown;
	/** Indices into the sequence below. */
	members: number[];
};

function signatureIdentity(
	block: Record<string, unknown>,
): { id: string; phase: unknown } | undefined {
	if (typeof block.textSignature !== "string") return undefined;
	try {
		const signature: unknown = JSON.parse(block.textSignature);
		if (
			isRecord(signature) &&
			signature.v === 1 &&
			typeof signature.id === "string" &&
			signature.id.length > 0
		)
			return { id: signature.id, phase: signature.phase };
	} catch {}
	return undefined;
}

/**
 * Match every stored message item of an assistant message against its blocks.
 *
 * The text blocks are grouped by the item id and phase in their signature;
 * every group must be one run in content order and name exactly one stored
 * message item. Unsigned thinking blocks before the first group belong to it,
 * those inside a group to that group, those after the last group to the last.
 * Thinking blocks between two groups can belong to either: every split is
 * tried in order and the first one that makes both items match is used. Other
 * blocks (tool calls, signed or redacted thinking) take nothing.
 *
 * Undefined when the message cannot be read this way: a text block without a
 * v1 signature, an id with no single matching item, or an item text that does
 * not match.
 */
export function matchLiftedMessage(
	content: readonly unknown[],
	items: readonly unknown[],
): LiftedItemMatch[] | undefined {
	type SequenceEntry = { entry: LiftedEntry; contentIndex: number };
	const sequence: SequenceEntry[] = [];
	const runs: TextRun[] = [];
	let ordinal = 0;
	for (let index = 0; index < content.length; index++) {
		const block = content[index];
		if (!isRecord(block)) continue;
		if (block.type === "thinking") {
			const thinkingOrdinal = ordinal++;
			if (isUnsignedThinking(block))
				sequence.push({
					entry: {
						kind: "thinking",
						text: block.thinking as string,
						ordinal: thinkingOrdinal,
					},
					contentIndex: index,
				});
			continue;
		}
		if (block.type !== "text") continue;
		if (typeof block.text !== "string") return undefined;
		const identity = signatureIdentity(block);
		if (!identity) return undefined;
		const last = runs.at(-1);
		if (last && last.id === identity.id && last.phase === identity.phase)
			last.members.push(sequence.length);
		else {
			if (
				runs.some(
					(run) => run.id === identity.id && run.phase === identity.phase,
				)
			)
				return undefined;
			runs.push({ ...identity, members: [sequence.length] });
		}
		sequence.push({
			entry: { kind: "text", text: block.text.replace(TAG_LABEL, "") },
			contentIndex: index,
		});
	}
	if (runs.length === 0) return undefined;

	const targets: { itemIndex: number; text: string }[] = [];
	for (const run of runs) {
		let found: { itemIndex: number; text: string } | undefined;
		for (let itemIndex = 0; itemIndex < items.length; itemIndex++) {
			const item = items[itemIndex];
			if (
				!isRecord(item) ||
				item.type !== "message" ||
				item.role !== "assistant" ||
				item.id !== run.id ||
				item.phase !== run.phase
			)
				continue;
			if (found || !Array.isArray(item.content)) return undefined;
			const text = concatenateOutputText(item.content);
			if (text === undefined) return undefined;
			found = { itemIndex, text };
		}
		if (!found) return undefined;
		targets.push(found);
	}

	const firstOf = (run: TextRun) => run.members[0];
	const lastOf = (run: TextRun) => run.members[run.members.length - 1];
	const solve = (
		runIndex: number,
		leading: readonly SequenceEntry[],
	): LiftedItemMatch[] | undefined => {
		const run = runs[runIndex];
		const own = sequence.slice(firstOf(run), lastOf(run) + 1);
		const next = runs[runIndex + 1];
		const boundary = sequence.slice(
			lastOf(run) + 1,
			next ? firstOf(next) : sequence.length,
		);
		const target = targets[runIndex];
		for (let split = next ? 0 : boundary.length; split <= boundary.length; ) {
			const entries = [...leading, ...own, ...boundary.slice(0, split)];
			const spans = matchLiftedItem(
				target.text,
				entries.map((value) => value.entry),
			);
			if (spans) {
				const match: LiftedItemMatch = {
					itemIndex: target.itemIndex,
					textBlocks: own
						.filter((value) => value.entry.kind === "text")
						.map((value) => value.contentIndex),
					spans,
					itemText: target.text,
				};
				if (!next) return [match];
				const rest = solve(runIndex + 1, boundary.slice(split));
				if (rest) return [match, ...rest];
			}
			split++;
		}
		return undefined;
	};
	return solve(0, sequence.slice(0, firstOf(runs[0])));
}

/**
 * Match the stored message item of an assistant message that has no text
 * block at all: a model that writes its reasoning inline and then calls a tool
 * with nothing visible in between (`<think>R</think>` + call). Oh My Pi lifts
 * the reasoning into a thinking block and keeps no text block, yet the stored
 * reply still holds a message item with the original text, and a warm request
 * sends it (real hosts 18.2.6 and 19.4.3).
 *
 * No block names that item, so `matchLiftedMessage` cannot bind it. The item
 * is accepted as the message's lifted reasoning only when all of these hold:
 * the message has no text block; its stored items hold exactly one message
 * item; that item's text reads, start to end, as spans of the message's
 * unsigned thinking blocks in order, with no character outside a span
 * (`matchLiftedItem` given no text entry); and every non-empty unsigned
 * thinking block took spans. What ties the item to the message is that it is
 * the one message item of this message's own stored reply, plus exact equality
 * with the message's own blocks. Once Magic Context empties or changes a block,
 * the text no longer equals the blocks and the item is not accepted.
 */
export function matchLiftedReplyWithoutText(
	content: readonly unknown[],
	items: readonly unknown[],
): LiftedItemMatch | undefined {
	const entries: Extract<LiftedEntry, { kind: "thinking" }>[] = [];
	let ordinal = 0;
	for (const block of content) {
		if (!isRecord(block)) continue;
		if (block.type === "text") return undefined;
		if (block.type !== "thinking") continue;
		const thinkingOrdinal = ordinal++;
		if (isUnsignedThinking(block))
			entries.push({
				kind: "thinking",
				text: block.thinking as string,
				ordinal: thinkingOrdinal,
			});
	}
	let itemIndex: number | undefined;
	for (let index = 0; index < items.length; index++) {
		const item = items[index];
		if (!isRecord(item) || item.type !== "message") continue;
		if (itemIndex !== undefined) return undefined;
		itemIndex = index;
	}
	if (itemIndex === undefined) return undefined;
	const item = items[itemIndex] as Record<string, unknown>;
	if (item.role !== "assistant" || !Array.isArray(item.content))
		return undefined;
	const itemText = concatenateOutputText(item.content);
	// An empty text has no span to read; the host does not replay it anyway.
	if (itemText === undefined || itemText.length === 0) return undefined;
	const spans = matchLiftedItem(itemText, entries);
	if (
		!spans ||
		entries.some((entry) => entry.text.length > 0 && !spans.has(entry.ordinal))
	)
		return undefined;
	return { itemIndex, textBlocks: [], spans, itemText };
}
