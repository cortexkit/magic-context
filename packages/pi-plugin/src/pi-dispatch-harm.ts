import type { LkgInputSnapshot } from "@magic-context/core/hooks/magic-context/lkg-slot";
import {
	type PiHarmPreparedRow,
	piHarmCapturePrepared,
	piHarmConversation,
	piHarmLetters,
	piHarmReadPrepared,
	piHarmSnapshot,
	piHarmTexts,
} from "./pi-dispatch-harm-text";

const MIN_PIECE = 40;
const STRETCH = 200;
const MIN_GROWTH_TOKENS = 2_000;
const TOKENS_PER_IMAGE = 1_600;
const NON_BMP = /[\uD800-\uDBFF]/;

export type PiDispatchHarm =
	| { kind: "removed-text"; size: number; unit: "letters" | "characters" }
	| { kind: "summary-missing"; size: number; unit: "percent missing" }
	| { kind: "request-larger"; size: number; unit: "estimated tokens" };

/** Read the summary messages Magic Context inserts, not an ordinary tagged user prompt. */
function historyHead(messages: readonly PiHarmPreparedRow[]): string[] {
	const result: string[] = [];
	let index = 0;
	while (
		messages[index]?.role === "system" ||
		messages[index]?.role === "developer"
	)
		index++;
	for (let slot = 0; slot < 2; slot++) {
		const row = messages[index + slot];
		if (row?.role !== "user") break;
		const text = row.visible.join("");
		const opener =
			slot === 0
				? /^\s*<(?:project-docs|user-profile|covered-system-messages|session-history|project-memory|memory-mural)>/
				: /^\s*<(?:session-history-since|knowledge-updates)>/;
		if (!opener.test(text)) break;
		result.push(text);
	}
	return result;
}

/** Return the share of one history slot found in the request, in order. */
function headCoverage(head: string, wire: string): number {
	if (!head || wire.includes(head)) return 1;
	// Each slot must retain three quarters of its letters and digits. Test short
	// stretches in order, not the opener: a single changed word can miss a few
	// stretches, but an intact opener cannot make a half-length slot pass.
	const step = Math.max(1, Math.min(24, Math.floor(head.length / 16)));
	let cursor = 0;
	let matched = 0;
	for (let start = 0; start < head.length; start += step) {
		const stretch = head.slice(start, start + step);
		const at = wire.indexOf(stretch, cursor);
		if (at < 0) continue;
		cursor = at + stretch.length;
		matched += stretch.length;
	}
	return matched / head.length;
}

function lettersCount(text: string): number {
	return NON_BMP.test(text) ? [...text].length : text.length;
}

/** Find an exact common stretch around an anchor, independently of text wrapping. */
function witness(
	source: string,
	other: string,
	one: number,
	two: number,
	anchorLength: number,
	kept: () => string,
): boolean {
	// We only need windows that cover the sampled anchor. Looking farther makes
	// repeated characters in otherwise unrelated text expensive to rule out.
	const reach = 2 * STRETCH - anchorLength;
	let left = 0;
	while (
		left < reach &&
		one > left &&
		two > left &&
		source.charCodeAt(one - left - 1) === other.charCodeAt(two - left - 1)
	)
		left++;
	let right = anchorLength;
	while (
		right < reach + anchorLength &&
		one + right < source.length &&
		two + right < other.length &&
		source.charCodeAt(one + right) === other.charCodeAt(two + right)
	)
		right++;
	if (left + right < STRETCH) return false;
	const common = source.slice(one - left, one + right);
	const remaining = kept();
	if (remaining.includes(common)) return false;
	if (!NON_BMP.test(common)) {
		for (let start = 0; start <= common.length - STRETCH; start++)
			if (!remaining.includes(common.slice(start, start + STRETCH)))
				return true;
	} else {
		const letters = [...common];
		for (let start = 0; start <= letters.length - STRETCH; start++)
			if (!remaining.includes(letters.slice(start, start + STRETCH).join("")))
				return true;
	}
	return false;
}

/** Sample sparsely on the shorter side: every 200-letter match must span an anchor. */
function returnedStretch(
	raw: string,
	wire: string,
	kept: () => string,
): number {
	const length = lettersCount(raw);
	if (length < MIN_PIECE || !wire) return 0;
	if (length <= STRETCH)
		return wire.includes(raw) && !kept().includes(raw) ? length : 0;
	if (wire.length < STRETCH) return 0;
	const [source, other] = raw.length < wire.length ? [raw, wire] : [wire, raw];
	const anchorLength = 24;
	for (
		let offset = 0;
		offset + anchorLength <= source.length;
		offset += STRETCH - anchorLength + 1
	) {
		const anchor = source.slice(offset, offset + anchorLength);
		if (anchor.includes("\0")) continue;
		for (
			let at = other.indexOf(anchor);
			at >= 0;
			at = other.indexOf(anchor, at + 1)
		)
			if (witness(source, other, offset, at, anchorLength, kept))
				return STRETCH;
	}
	return 0;
}

/** A quick negative witness before allocating a large punctuation-free copy. */
function possibleRawAnchors(needle: string): RegExp | undefined {
	// Each 200-letter window covers one 24-letter anchor sampled every 177
	// letters. This filter is only useful for a small amount of new wire text.
	if (needle.length > 2048) return undefined;
	const alternatives: string[] = [];
	for (const part of needle.split("\0")) {
		if (part.length < STRETCH) continue;
		for (let offset = 0; offset + 24 <= part.length; offset += 177) {
			const chunk = part.slice(offset, offset + 24);
			if (!/^[A-Za-z0-9]+$/.test(chunk)) return undefined;
			// Ignoring non-ASCII letters here is safe: a positive is checked with
			// the Unicode reader. This cheap prefilter may only rule out a match.
			alternatives.push([...chunk].join("[^A-Za-z0-9]*"));
		}
	}
	return alternatives.length ? new RegExp(alternatives.join("|")) : /(?!) /;
}

/** Decide whether a difference from the exact comparison should stop the request. */
export function piDispatchHarm(options: {
	payload: unknown;
	returned?: readonly unknown[];
	prepared?: readonly PiHarmPreparedRow[];
	before?: readonly LkgInputSnapshot[];
	contextWindow?: number;
	unknownConversation?: boolean;
	knownCursorRoot?: boolean;
	nativeReplayChars?: number;
}): PiDispatchHarm | undefined {
	if (options.nativeReplayChars !== undefined)
		return {
			kind: "removed-text",
			size: options.nativeReplayChars,
			unit: "characters",
		};
	const preparedRows =
		options.prepared ?? options.returned?.map(piHarmCapturePrepared) ?? [];
	const prepared = piHarmReadPrepared(preparedRows);
	const wire = piHarmTexts(
		options.unknownConversation
			? options.payload
			: piHarmConversation(options.payload),
	);
	const growth =
		(wire.chars - prepared.chars) / 4 +
		Math.max(0, wire.images - prepared.images) * TOKENS_PER_IMAGE;
	if (
		!options.unknownConversation &&
		growth > MIN_GROWTH_TOKENS &&
		!(options.contextWindow && growth <= options.contextWindow * 0.02)
	)
		return {
			kind: "request-larger",
			size: Math.ceil(growth),
			unit: "estimated tokens",
		};
	const exact = new Set(prepared.texts);
	const normalized = new Map<string, string>();
	const letters = (text: string) => {
		const found = normalized.get(text);
		if (found !== undefined) return found;
		const value = piHarmLetters(text);
		normalized.set(text, value);
		return value;
	};
	const newTexts = wire.texts.map((text) =>
		exact.has(text) ? "\0" : letters(text),
	);
	// An unchanged text is a boundary: only letters the pass did not return
	// count toward the stretch. New text from neighbouring rows counts together.
	const newSize = newTexts.reduce(
		(total, text) => total + (text === "\0" ? 0 : text.length),
		0,
	);
	// Do not reopen the input snapshots unless a difference could carry a piece
	// large enough to have been removed. The usual host-only edit stops here.
	if (newSize >= MIN_PIECE && options.before?.length) {
		let remaining: string | undefined;
		const kept = () => (remaining ??= prepared.texts.map(letters).join(""));
		const needle = newTexts.join("");
		const anchors = possibleRawAnchors(needle);
		if (needle.split("\0").some((text) => text.length >= MIN_PIECE)) {
			for (const snapshot of options.before) {
				for (const text of piHarmTexts(piHarmSnapshot(snapshot.fields)).texts) {
					if (text.length < MIN_PIECE || exact.has(text)) continue;
					if (
						anchors &&
						text.length > 4096 &&
						!text.includes("⟦") &&
						piHarmLetters(text.slice(0, 4096)).length > STRETCH &&
						!anchors.test(text)
					)
						continue;
					const size = returnedStretch(piHarmLetters(text), needle, kept);
					if (size) return { kind: "removed-text", size, unit: "letters" };
				}
			}
		}
	}
	if (options.unknownConversation) return undefined;
	if (!options.knownCursorRoot) {
		const head = historyHead(preparedRows);
		if (head.length) {
			let conversation: string | undefined;
			const exactWire = new Set(wire.texts);
			for (const text of head) {
				if (exactWire.has(text)) continue;
				conversation ??= wire.texts.map(letters).join("");
				const coverage = headCoverage(letters(text), conversation);
				if (coverage < 0.75)
					return {
						kind: "summary-missing",
						size: Math.round(100 * (1 - coverage)),
						unit: "percent missing",
					};
			}
		}
	}
	return undefined;
}
