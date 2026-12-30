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
 * out of the stored item. A text block without a signature, which Oh My Pi's
 * assistant-message hook rewrote, is compared through that hook's own cleanup
 * instead (see `matchLiftedMessage`).
 *
 * `matchLiftedReplyWithoutText` does the same for a message with no text
 * block, whose stored item holds nothing but lifted reasoning.
 */

import { isRecord } from "@magic-context/core/shared/record-type-guard";

import {
	concatenateOutputText,
	isPiDropPlaceholder,
} from "./pi-responses-output-text";
import { ompHookCleanedText } from "./strip-tag-prefix";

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

/** Compare lifted spans without the block label; dispatch checks the prepared wire label separately. */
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
	| {
			readonly kind: "text";
			readonly text: string;
			/**
			 * Set for a text block that lost its signature to Oh My Pi's
			 * assistant-message hook: the hook's own cleanup
			 * (`ompHookCleanedText`). The block's piece of the item text is then
			 * read as what the hook turned it into (see `matchLiftedMessage`).
			 */
			readonly clean?: (piece: string, legacy: boolean) => string;
	  }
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
 * Where a thinking entry leaves the reading of `itemText` at `position`: the
 * spans it takes (none, when the item text here holds no span that begins its
 * text) and the position after them, or undefined when it begins spans that
 * cannot be read to the end of its text. The rules are those listed at
 * `matchLiftedItem`; `sawText` says whether a text entry came before.
 */
function takeThinking(
	itemText: string,
	position: number,
	text: string,
	sawText: boolean,
): { position: number; taken: LiftedSpan[] } | undefined {
	if (text.length === 0) return { position, taken: [] };
	const opening = openingAt(itemText, position);
	if (opening === undefined) {
		if (
			!sawText &&
			position === 0 &&
			itemText.startsWith(text + BARE_CLOSE, 0)
		) {
			const end = text.length + BARE_CLOSE.length;
			return { position: end, taken: [[0, end]] };
		}
		return { position, taken: [] };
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
	return { position, taken };
}

/** `itemText` read as its entries: see `matchLiftedItem`. */
interface LiftedReading {
	spans: Map<number, LiftedSpan[]>;
	/** For each text entry with `clean`, by entry index: its piece of the item text. */
	pieces: Map<number, LiftedSpan>;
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
 * - A text block with `clean` (one Oh My Pi's assistant-message hook
 *   rewrote) takes a piece of the item text whose cleanup by that hook is
 *   exactly its text (`readWithCleanedText`).
 *
 * Without a `clean` entry there is one way to go on at every point, so the
 * result is deterministic.
 */
export function matchLiftedItem(
	itemText: string,
	entries: readonly LiftedEntry[],
): Map<number, LiftedSpan[]> | undefined {
	return readLiftedItem(itemText, entries)?.spans;
}

function readLiftedItem(
	itemText: string,
	entries: readonly LiftedEntry[],
): LiftedReading | undefined {
	if (entries.some((entry) => entry.kind === "text" && entry.clean)) {
		// Prefer the legacy reading so replies saved by that cleanup stay valid.
		// Mixing rules within one search could make a previously unambiguous
		// reply ambiguous, even though its save hook used just one rule.
		return (
			readWithCleanedText(itemText, entries, true) ??
			readWithCleanedText(itemText, entries, false)
		);
	}
	const spans = new Map<number, LiftedSpan[]>();
	let position = 0;
	let sawText = false;
	for (const entry of entries) {
		if (entry.kind === "text") {
			sawText = true;
			const next = consumeVisibleText(itemText, position, entry.text);
			if (next === undefined) return undefined;
			position = next;
			continue;
		}
		const step = takeThinking(itemText, position, entry.text, sawText);
		if (step === undefined) return undefined;
		if (step.taken.length > 0) spans.set(entry.ordinal, step.taken);
		position = step.position;
	}
	return position === itemText.length
		? { spans, pieces: new Map() }
		: undefined;
}

/**
 * Bound on the pieces `readWithCleanedText` tries for one item. Every real
 * reply needs a handful; a reply that needs more is refused, so a long text
 * full of opening tags cannot make the request check slow.
 */
const MAX_PIECE_TRIALS = 4096;

/**
 * Read `itemText` as `entries` when some text entries carry the hook's
 * cleanup (`clean`). Such an entry takes the piece of the item text from where
 * the reading stands to some end, and the hook's cleanup of the piece must be
 * exactly the block's text: the model's own echoed tag notation and the white
 * space the hook trims are the only characters of the piece not compared one
 * by one, because the hook removed them from the block. A piece that still
 * holds notation or such white space while its block holds the same is
 * refused, since the hook would have removed them. Every other entry is read
 * as `matchLiftedItem` describes.
 *
 * A piece may end where the item text continues with a listed opening tag, at
 * the end of the item text, or right after the block's own text. Several ends
 * can fit when a piece holds an opening tag as plain text, so every end is
 * tried: the item is read only when exactly one way through the entries
 * consumes the whole item text, and refused when none or more than one does,
 * or when the reading needs more than `MAX_PIECE_TRIALS` tries.
 */
function readWithCleanedText(
	itemText: string,
	entries: readonly LiftedEntry[],
	legacy: boolean,
): LiftedReading | undefined {
	const openings: number[] = [];
	for (let at = 0; at < itemText.length; at++)
		if (openingAt(itemText, at) !== undefined) openings.push(at);
	const spans = new Map<number, LiftedSpan[]>();
	const pieces = new Map<number, LiftedSpan>();
	let found: LiftedReading | undefined;
	let readings = 0;
	let trials = 0;
	const done = () => readings > 1 || trials > MAX_PIECE_TRIALS;
	const visit = (index: number, position: number, sawText: boolean) => {
		if (index === entries.length) {
			if (position !== itemText.length) return;
			readings++;
			found = { spans: new Map(spans), pieces: new Map(pieces) };
			return;
		}
		const entry = entries[index];
		if (entry.kind === "thinking") {
			const step = takeThinking(itemText, position, entry.text, sawText);
			if (step === undefined) return;
			if (step.taken.length > 0) spans.set(entry.ordinal, step.taken);
			visit(index + 1, step.position, sawText);
			spans.delete(entry.ordinal);
			return;
		}
		if (!entry.clean) {
			const next = consumeVisibleText(itemText, position, entry.text);
			if (next !== undefined) visit(index + 1, next, true);
			return;
		}
		const ends = new Set<number>();
		if (itemText.startsWith(entry.text, position))
			ends.add(position + entry.text.length);
		for (const at of openings) if (at >= position) ends.add(at);
		ends.add(itemText.length);
		for (const end of [...ends].sort((a, b) => a - b)) {
			if (++trials > MAX_PIECE_TRIALS) return;
			const piece = itemText.slice(position, end);
			if (entry.clean(piece, legacy) !== entry.text) continue;
			pieces.set(index, [position, end]);
			visit(index + 1, end, true);
			pieces.delete(index);
			if (done()) return;
		}
	};
	visit(0, 0, false);
	return readings === 1 && trials <= MAX_PIECE_TRIALS ? found : undefined;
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
	/**
	 * Set when the message has text blocks without a signature, read by the
	 * hook's cleanup: for each such block, its content index, its piece of the
	 * item text, and the text the piece stands for (the block's text without
	 * the label tagging puts in front).
	 */
	readonly pieces?: readonly {
		readonly contentIndex: number;
		readonly span: LiftedSpan;
		readonly text: string;
	}[];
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
 * Undefined when the message cannot be read this way: a text block whose
 * signature is not v1 with an id, an id with no single matching item, or an
 * item text that does not match.
 *
 * A text block with no `textSignature` at all is one Oh My Pi's
 * assistant-message hook rewrote: Magic Context's hook removes the tag notation
 * the model echoed (`§N§`) and the white space around the text, and Oh My Pi
 * then drops the block's signature. When the hook rewrote some, but not all,
 * of the text blocks that came from one stored item, the host cannot copy the
 * cleaned texts into that item (it pairs text blocks with output_text parts
 * one to one), so the item keeps the model's text. A message with such a
 * block is read only when its stored items hold exactly one message item, an
 * assistant's: every text block and every unsigned thinking block then
 * belongs to that item, a signed text block must name it by id and phase, and
 * each unsigned text block takes the piece of the item text that the hook's
 * current or legacy cleanup (`ompHookCleanedText`, with the message's `provider`)
 * turns into exactly the block's text (see `readWithCleanedText`).
 */
export function matchLiftedMessage(
	content: readonly unknown[],
	items: readonly unknown[],
	provider = "unknown",
): LiftedItemMatch[] | undefined {
	type SequenceEntry = { entry: LiftedEntry; contentIndex: number };
	const sequence: SequenceEntry[] = [];
	const runs: TextRun[] = [];
	let unsigned = false;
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
		if (!("textSignature" in block)) {
			// The hook never leaves a block with nothing visible in it on these
			// providers: it keeps the original text when its cleanup would leave
			// none, and a block it did not change keeps its signature.
			if (!/\S/u.test(block.text)) return undefined;
			unsigned = true;
			sequence.push({
				entry: {
					kind: "text",
					text: block.text.replace(TAG_LABEL, ""),
					// A drop placeholder is text Magic Context itself wrote into
					// the stored item (`rewriteNativeAssistantTexts`); the hook never
					// saw it, so it must equal its block as it stands.
					clean: (piece, legacy) =>
						isPiDropPlaceholder(piece)
							? piece
							: ompHookCleanedText(piece, provider, legacy),
				},
				contentIndex: index,
			});
			continue;
		}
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
	if (unsigned) {
		const match = matchOneItem(sequence, runs, items);
		return match && [match];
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
 * The reading of a message with an unsigned text block (see
 * `matchLiftedMessage`): every entry belongs to the one assistant message item
 * of the stored reply, which every signed text block must name.
 */
function matchOneItem(
	sequence: readonly { entry: LiftedEntry; contentIndex: number }[],
	runs: readonly TextRun[],
	items: readonly unknown[],
): LiftedItemMatch | undefined {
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
	if (runs.some((run) => run.id !== item.id || run.phase !== item.phase))
		return undefined;
	const itemText = concatenateOutputText(item.content);
	if (itemText === undefined) return undefined;
	const reading = readLiftedItem(
		itemText,
		sequence.map((value) => value.entry),
	);
	if (!reading) return undefined;
	return {
		itemIndex,
		textBlocks: sequence
			.filter((value) => value.entry.kind === "text")
			.map((value) => value.contentIndex),
		spans: reading.spans,
		itemText,
		pieces: [...reading.pieces].map(([index, span]) => ({
			contentIndex: sequence[index].contentIndex,
			span,
			text: sequence[index].entry.text,
		})),
	};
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

/** One piece of a span that runs over a stored item border. */
export interface LiftedCrossingPiece {
	/** Index of the message item in `providerPayload.items`. */
	readonly itemIndex: number;
	/** Thinking ordinal of the block that holds this piece's text. */
	readonly ordinal: number;
	/** The piece in the item text, tags included. */
	readonly span: LiftedSpan;
}

/** A reply read by `matchLiftedSpanAcrossItems`. */
export interface LiftedSpanAcrossItems {
	/** Every stored message item, in order, read as its blocks. */
	readonly matches: readonly LiftedItemMatch[];
	/**
	 * Every span that runs over an item border: its piece in each item, in
	 * order (the opening part first, then each carried-in part).
	 */
	readonly crossings: readonly (readonly LiftedCrossingPiece[])[];
}

/** The fenced form: Oh My Pi closes it at the item border, so it never carries. */
const FENCE_OPEN = "```thinking\n";

/**
 * The stored items `matchLiftedSpanAcrossItems` can read at all: two or more
 * message items, or one message item directly followed by a reasoning item,
 * and some message item whose text holds an opening of a known form (a span
 * left open has one). One scan of the items, so callers can skip the full
 * match on replies that cannot hold such a span.
 */
export function mayHoldSpanAcrossItems(items: readonly unknown[]): boolean {
	let messages = 0;
	let followedByReasoning = false;
	let opening = false;
	for (let index = 0; index < items.length; index++) {
		const item = items[index];
		if (!isRecord(item) || item.type !== "message") continue;
		messages++;
		const next = items[index + 1];
		followedByReasoning = isRecord(next) && next.type === "reasoning";
		if (!opening && Array.isArray(item.content)) {
			const text = concatenateOutputText(item.content);
			opening =
				text !== undefined &&
				LIFTED_REASONING_TAGS.some((tag) => text.includes(tag.open));
		}
	}
	// Both conditions only save work: `matchLiftedSpanAcrossItems` checks the
	// message count and the opening itself and decides every reply alone.
	return opening && (messages > 1 || (messages === 1 && followedByReasoning));
}

/**
 * The tails a reasoning item's streamed summary leaves on the open thinking
 * block it was merged into: with OpenAI's full event sequence each summary
 * part is followed by two line feeds (`appendReasoningSummaryPartDone`,
 * pi-ai openai-shared.ts), with text deltas or text-done events only the
 * parts are joined with nothing between them. Measured with the host's own
 * stream code for one to three parts on 17.1.7 to 19.4.4. Empty strings are
 * left out: a block without a tail is the plain case.
 */
function summaryTails(reasoning: Record<string, unknown>): string[] {
	if (!Array.isArray(reasoning.summary)) return [];
	const parts: string[] = [];
	for (const part of reasoning.summary) {
		if (
			!isRecord(part) ||
			part.type !== "summary_text" ||
			typeof part.text !== "string"
		)
			return [];
		parts.push(part.text);
	}
	const tails = new Set([
		parts.map((part) => `${part}\n\n`).join(""),
		parts.join(""),
	]);
	tails.delete("");
	return [...tails];
}

/**
 * Whether a thinking block's signature is the reasoning item `reasoning`, by
 * Oh My Pi's own rule for tying the two (`signatureCoveredByPayload`,
 * pi-coding-agent session-persistence.ts): the signature is that item as
 * JSON, matched on `encrypted_content` when it is non-empty, otherwise on
 * `id`.
 */
function signatureNames(
	signature: unknown,
	reasoning: Record<string, unknown>,
): boolean {
	if (typeof signature !== "string") return false;
	let parsed: unknown;
	try {
		parsed = JSON.parse(signature);
	} catch {
		return false;
	}
	if (!isRecord(parsed) || parsed.type !== "reasoning") return false;
	if (
		typeof parsed.encrypted_content === "string" &&
		parsed.encrypted_content.length > 0
	)
		return reasoning.encrypted_content === parsed.encrypted_content;
	if (typeof parsed.id === "string" && parsed.id.length > 0)
		return reasoning.id === parsed.id;
	return false;
}

type AcrossEntry =
	| {
			readonly kind: "text";
			readonly text: string;
			readonly id: string;
			readonly phase: unknown;
			readonly contentIndex: number;
	  }
	| {
			readonly kind: "thinking";
			readonly text: string;
			readonly ordinal: number;
			/** No signature, no `summary` key, not redacted (`isUnsignedThinking`). */
			readonly plain: boolean;
			readonly block: Record<string, unknown>;
	  };

/**
 * Consume `text` (a text block) at `position` in `itemText`, the way
 * `matchLiftedItem` does: character for character, with a `</think>` the
 * host deleted from the visible text consumed with it. Returns the new
 * position, or undefined when the text is not there.
 */
function consumeVisibleText(
	itemText: string,
	position: number,
	text: string,
): number | undefined {
	let offset = 0;
	for (;;) {
		if (
			itemText.startsWith(BARE_CLOSE, position) &&
			!text.startsWith(BARE_CLOSE, offset)
		) {
			position += BARE_CLOSE.length;
			continue;
		}
		if (offset === text.length) return position;
		if (
			position >= itemText.length ||
			itemText.charCodeAt(position) !== text.charCodeAt(offset)
		)
			return undefined;
		position++;
		offset++;
	}
}

/**
 * Match a reply in which the model opened an inline reasoning tag in one
 * stored message item and did not close it there. Oh My Pi's
 * inline-tag scanner keeps the span open across the item border: the next
 * message item's text, up to the closing tag (or all of it), becomes a new
 * thinking block, and a provider reasoning item streamed while the span is
 * open has its summary appended to the open block, which then carries
 * `summary: true` and, until the session is saved, that item's signature.
 * The stored items keep the model's text and a warm request sends them all
 * (pi-ai `utils/leaked-thinking-stream.ts`, `dialect/thinking.ts`,
 * `providers/openai-shared.ts`, 17.1.7 to 19.4.4; real hosts 18.2.6, 18.9.0,
 * 19.4.3 and 19.4.4).
 *
 * Only for a reply that `matchLiftedMessage` and `matchLiftedReplyWithoutText`
 * do not read; the caller tries those first. The stored items are read in
 * order against the message's thinking and text blocks in order, and the
 * reply is accepted only when every stored message item is read from its
 * first character to its last:
 *
 * - Within an item, text blocks and spans are read as `matchLiftedItem` reads
 *   them; a text block must be signed with this item's id and phase. The
 *   bare-`</think>` form of prefilled reasoning is read only at the start of
 *   the first message item.
 * - A span still open at the end of an item, in any form but the fenced one,
 *   carries into the next message item, and only when nothing but reasoning
 *   items stands between the two. That item's text up to the first closing
 *   tag of the same form (or all of it) must be exactly the text of the next
 *   thinking block that takes text; after the closing tag the item is read as
 *   above. A fenced span ends at the border (the host closes the fence there)
 *   and the next item is read from its start. Every message item after the
 *   first must follow an item that ended inside a span.
 * - When the next stored item after an item that ends inside a span is a
 *   reasoning item R, the block that read that last span may end with one
 *   of R's summary tails (`summaryTails`). Such a block may carry
 *   `summary: true` and a signature that names R; any other block with a
 *   signature or a `summary` key is the provider's own and takes no text.
 *   Two reasoning items in a row after such an item are not read.
 * - At the end every text block and every non-empty block without a
 *   signature or `summary` key has taken text. A reply with one message item
 *   is read only when its block holds a summary tail; without one the
 *   existing readings already decide it.
 *
 * Every accepted item text is a string built from the message's own blocks
 * and the stored R in the same reply. So a block whose text this plugin
 * replaced earlier in the pass (a drop placeholder, compressed old text, or
 * cleared reasoning) no longer matches, and the reply is refused.
 */
export function matchLiftedSpanAcrossItems(
	content: readonly unknown[],
	items: readonly unknown[],
): LiftedSpanAcrossItems | undefined {
	// Only saves work on replies that cannot hold such a span; the reading
	// below decides every reply alone.
	if (!mayHoldSpanAcrossItems(items)) return undefined;
	const sequence: AcrossEntry[] = [];
	let ordinal = 0;
	for (let index = 0; index < content.length; index++) {
		const block = content[index];
		if (!isRecord(block)) continue;
		if (block.type === "thinking") {
			const thinkingOrdinal = ordinal++;
			if (typeof block.thinking !== "string") continue;
			sequence.push({
				kind: "thinking",
				text: block.thinking,
				ordinal: thinkingOrdinal,
				plain: isUnsignedThinking(block),
				block,
			});
			continue;
		}
		if (block.type !== "text") continue;
		if (typeof block.text !== "string") return undefined;
		const identity = signatureIdentity(block);
		if (!identity) return undefined;
		sequence.push({
			kind: "text",
			text: block.text.replace(TAG_LABEL, ""),
			id: identity.id,
			phase: identity.phase,
			contentIndex: index,
		});
	}

	const matches: LiftedItemMatch[] = [];
	const crossings: LiftedCrossingPiece[][] = [];
	let cursor = 0;
	let messages = 0;
	let tailed = false;
	// The open span at the end of the previous message item, if any, and
	// whether anything but reasoning items stood after that item since.
	let open: (typeof LIFTED_REASONING_TAGS)[number] | undefined;
	let blocked = false;
	let crossing: LiftedCrossingPiece[] | undefined;

	for (let itemIndex = 0; itemIndex < items.length; itemIndex++) {
		const item = items[itemIndex];
		if (!isRecord(item)) return undefined;
		if (item.type === "reasoning") continue;
		if (item.type === "function_call" || item.type === "custom_tool_call") {
			blocked = true;
			continue;
		}
		// Any other item leaves the turn unmodeled for the request check.
		if (item.type !== "message") return undefined;
		if (item.role !== "assistant" || !Array.isArray(item.content))
			return undefined;
		const text = concatenateOutputText(item.content);
		if (text === undefined || !/\S/u.test(text)) return undefined;
		if (messages > 0 && (open === undefined || blocked)) return undefined;
		const carry = open !== undefined && open.open !== FENCE_OPEN ? open : null;
		messages++;

		// R, when it stands directly after this item.
		const after = items[itemIndex + 1];
		const reasoning =
			isRecord(after) && after.type === "reasoning" ? after : undefined;
		const afterReasoning = items[itemIndex + 2];
		const tails = reasoning !== undefined ? summaryTails(reasoning) : [];

		/**
		 * Whether the block at `entry` reads `content`, a span running to the
		 * end of this item: exactly, or (when R follows) followed by one of R's
		 * summary tails. A block with a signature or a `summary` key may read
		 * it only with a tail.
		 */
		const readsOpenEnd = (
			entry: Extract<AcrossEntry, { kind: "thinking" }>,
			read: string,
		): "plain" | "tail" | undefined => {
			if (!entry.text.startsWith(read)) return undefined;
			const rest = entry.text.slice(read.length);
			if (rest.length === 0) return entry.plain ? "plain" : undefined;
			if (!tails.includes(rest) || reasoning === undefined) return undefined;
			if (entry.plain) return "tail";
			const block = entry.block;
			if (
				block.redacted === true ||
				("summary" in block && block.summary !== true) ||
				(block.thinkingSignature !== undefined &&
					!signatureNames(block.thinkingSignature, reasoning))
			)
				return undefined;
			return "tail";
		};

		const spans = new Map<number, LiftedSpan[]>();
		const textBlocks: number[] = [];
		let position = 0;
		let endsOpen: (typeof LIFTED_REASONING_TAGS)[number] | undefined;
		let endPiece: LiftedCrossingPiece | undefined;
		let sawText = false;

		if (carry) {
			const close = text.indexOf(carry.close);
			const part = close === -1 ? text : text.slice(0, close);
			const end = close === -1 ? text.length : close + carry.close.length;
			// An empty part (the item starts with the closing tag) is never read:
			// every block that can read a carried-in part holds text.
			// The next block that takes text reads the carried-in part; the
			// provider's own blocks and empty blocks before it take nothing.
			let reader: Extract<AcrossEntry, { kind: "thinking" }> | undefined;
			for (; cursor < sequence.length; cursor++) {
				const entry = sequence[cursor];
				if (entry.kind === "text") return undefined;
				if (entry.plain) {
					if (entry.text.length === 0) continue;
					reader = entry;
					break;
				}
				if (close === -1 && readsOpenEnd(entry, part) === "tail") {
					reader = entry;
					break;
				}
			}
			if (!reader) return undefined;
			if (close === -1) {
				const how = readsOpenEnd(reader, part);
				if (!how) return undefined;
				if (how === "tail") tailed = true;
				endsOpen = carry;
			} else if (reader.text !== part) return undefined;
			cursor++;
			spans.set(reader.ordinal, [[0, end]]);
			const piece = {
				itemIndex,
				ordinal: reader.ordinal,
				span: [0, end] as const,
			};
			crossing?.push(piece);
			if (close === -1) endPiece = piece;
			else crossing = undefined;
			position = end;
		}

		while (position < text.length) {
			const entry = sequence[cursor];
			if (entry === undefined) return undefined;
			if (entry.kind === "text") {
				if (entry.id !== item.id || entry.phase !== item.phase)
					return undefined;
				const next = consumeVisibleText(text, position, entry.text);
				if (next === undefined) return undefined;
				position = next;
				sawText = true;
				textBlocks.push(entry.contentIndex);
				cursor++;
				continue;
			}
			if (entry.plain && entry.text.length === 0) {
				cursor++;
				continue;
			}
			const opening = openingAt(text, position);
			if (opening === undefined) {
				if (!entry.plain) {
					cursor++;
					continue;
				}
				// Prefilled reasoning ended by a bare `</think>`, read only where
				// `matchLiftedItem` reads it in a reply's first item.
				if (
					messages === 1 &&
					!sawText &&
					position === 0 &&
					text.startsWith(entry.text + BARE_CLOSE, 0)
				) {
					const end = entry.text.length + BARE_CLOSE.length;
					spans.set(entry.ordinal, [[0, end]]);
					position = end;
					cursor++;
					continue;
				}
				return undefined;
			}
			// Spans in a row whose texts join to the block's text, the last one
			// possibly open to the end of the item.
			const taken: LiftedSpan[] = [];
			let joined = "";
			let tag: typeof opening | undefined = opening;
			let at = position;
			let how: "plain" | "tail" | undefined;
			let lastTag = opening;
			while (tag !== undefined) {
				const start = at;
				const contentStart = start + tag.open.length;
				const close = text.indexOf(tag.close, contentStart);
				const spanText =
					close === -1
						? text.slice(contentStart)
						: text.slice(contentStart, close);
				lastTag = tag;
				if (close === -1) {
					how = readsOpenEnd(entry, joined + spanText);
					if (how === undefined) break;
					taken.push([start, text.length]);
					at = text.length;
					break;
				}
				if (!entry.plain || !entry.text.startsWith(joined + spanText)) break;
				joined += spanText;
				at = close + tag.close.length;
				taken.push([start, at]);
				if (joined === entry.text) {
					how = "plain";
					break;
				}
				tag = openingAt(text, at);
			}
			if (how === undefined) {
				// The provider's own block takes nothing; any other block must
				// read text here.
				if (!entry.plain) {
					cursor++;
					continue;
				}
				return undefined;
			}
			if (how === "tail") tailed = true;
			spans.set(entry.ordinal, taken);
			position = at;
			cursor++;
			if (at === text.length && taken.at(-1)?.[1] === text.length) {
				const last = taken[taken.length - 1];
				if (text.indexOf(lastTag.close, last[0] + lastTag.open.length) === -1) {
					endsOpen = lastTag;
					crossing = undefined;
					endPiece = { itemIndex, ordinal: entry.ordinal, span: last };
				}
			}
		}
		// An empty text block of this item that follows its last character.
		while (true) {
			const entry = sequence[cursor];
			if (
				entry?.kind !== "text" ||
				entry.id !== item.id ||
				entry.phase !== item.phase ||
				consumeVisibleText(text, position, entry.text) !== position
			)
				break;
			textBlocks.push(entry.contentIndex);
			cursor++;
		}

		// Two reasoning items directly after an item that ends inside a span:
		// not measured on a host, so not read.
		if (
			endsOpen !== undefined &&
			reasoning !== undefined &&
			isRecord(afterReasoning) &&
			afterReasoning.type === "reasoning"
		)
			return undefined;
		matches.push({ itemIndex, textBlocks, spans, itemText: text });
		open = endsOpen;
		blocked = false;
		// A span still open at the end of this item (`endPiece` is set exactly
		// when `endsOpen` is) starts a new crossing, or continues the one this
		// item carried in. A span in the fenced form (```thinking) ends at the
		// border, because the host closes the fence there: the next item
		// carries nothing in, so its crossing keeps one piece and is dropped
		// below with every other crossing that never reached a second item.
		if (endPiece === undefined) crossing = undefined;
		else if (!crossing) {
			crossing = [endPiece];
			crossings.push(crossing);
		}
	}

	for (; cursor < sequence.length; cursor++) {
		const entry = sequence[cursor];
		if (entry.kind === "text" || (entry.plain && entry.text.length > 0))
			return undefined;
	}
	if (messages === 0 || (messages === 1 && !tailed)) return undefined;
	return {
		matches,
		crossings: crossings.filter((pieces) => pieces.length > 1),
	};
}
