import type { LkgInputSnapshot } from "@magic-context/core/hooks/magic-context/lkg-slot";
import {
	PI_HARM_CHARS_PER_TOKEN,
	PI_HARM_TOKENS_PER_IMAGE,
	type PiHarmPreparedRow,
	piHarmCapturePrepared,
	piHarmConversation,
	piHarmLetters,
	piHarmReadPrepared,
	piHarmSnapshot,
	piHarmTexts,
} from "./pi-dispatch-harm-text";
import {
	piVisitNovelWindows,
	piVisitWindows,
	piWindowFilter,
	piWindowHash,
} from "./pi-dispatch-harm-windows";

const MIN_PIECE = 40;
const STRETCH = 200;
const MIN_GROWTH_TOKENS = 2_000;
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

/** Count matching stretches anywhere in the request, without spending a copy twice. */
function headCoverage(head: string, wire: string): number {
	if (!head || wire.includes(head)) return 1;
	// Count full stretches wherever they occur. A quote in the final prompt
	// cannot move a search cursor past intact summary text near the beginning.
	const letters = NON_BMP.test(head) ? [...head] : head;
	// Unrelated prose readily supplies short matches. Require at least six
	// letters even for a short summary, where the tag takes up more space.
	const step = Math.max(6, Math.min(24, Math.floor(letters.length / 16)));
	const chunks = new Map<string, number>();
	const filter = piWindowFilter(letters.length / step);
	const mask = filter.length - 1;
	const slice = (from: number, to?: number) =>
		typeof letters === "string"
			? letters.slice(from, to)
			: letters.slice(from, to).join("");
	const complete = letters.length - (letters.length % step);
	for (let start = 0; start < complete; start += step) {
		const chunk = slice(start, start + step);
		chunks.set(chunk, (chunks.get(chunk) ?? 0) + 1);
		filter[piWindowHash(chunk) & mask] = 1;
	}
	const tail = slice(complete);
	let tailAt = tail ? wire.indexOf(tail) : -1;
	let endOfMatch = 0;
	let matched = 0;
	piVisitWindows(wire, step, (hash, start, end) => {
		if (start < endOfMatch || !filter[hash & mask]) return;
		const chunk = wire.slice(start, end);
		const count = chunks.get(chunk);
		if (!count) return;
		// Use non-overlapping wire stretches so the same text can't count
		// more than once when the summary has repetitions.
		if (tailAt >= 0 && tailAt + tail.length > start && tailAt < end)
			tailAt = wire.indexOf(tail, end);
		chunks.set(chunk, count - 1);
		endOfMatch = end;
		matched += step;
		return matched === complete;
	});
	return (
		(matched + (tailAt < 0 ? 0 : letters.length - complete)) / letters.length
	);
}

function lettersCount(text: string): number {
	if (!NON_BMP.test(text)) return text.length;
	let count = 0;
	for (let index = 0; index < text.length; count++) {
		const code = text.codePointAt(index) as number;
		index += code > 0xffff ? 2 : 1;
	}
	return count;
}

/** Keep exact text only for request windows absent from the prepared conversation. */
function newWindows(wire: string, kept: string): (text: string) => boolean {
	const windows = new Set<string>();
	const filter = piWindowFilter(wire.length);
	const mask = filter.length - 1;
	piVisitNovelWindows(kept, wire, STRETCH, (hash, start, end, second) => {
		filter[hash & mask] |= 1;
		filter[second & mask] |= 2;
		windows.add(wire.slice(start, end));
		return undefined;
	});
	return (text) =>
		windows.size > 0 &&
		piVisitWindows(
			text,
			STRETCH,
			(hash, start, end, second) =>
				!!(filter[hash & mask] & 1) &&
				!!(filter[second & mask] & 2) &&
				windows.has(text.slice(start, end)),
			true,
		);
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
		(wire.chars - prepared.chars) / PI_HARM_CHARS_PER_TOKEN +
		Math.max(0, wire.images - prepared.images) * PI_HARM_TOKENS_PER_IMAGE;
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
	const newSize = newTexts.reduce(
		(total, text) => total + (text === "\0" ? 0 : lettersCount(text)),
		0,
	);
	// Do not reopen the input snapshots unless a difference could carry a piece
	// large enough to have been removed. The usual host-only edit stops here.
	if (newSize >= MIN_PIECE && options.before?.length) {
		const keptTexts = prepared.texts.map(letters);
		const keptValues = new Set(keptTexts);
		// Unchanged letters separate new stretches, even when the host moved
		// white space or rewrote an icon. Neighbouring new texts count together.
		for (let index = 0; index < newTexts.length; index++) {
			const text = newTexts[index];
			if (keptValues.has(text)) {
				newTexts[index] = "\0";
				continue;
			}
			const prefix = keptTexts[index];
			if (
				prefix &&
				prefix.length >= STRETCH * 4 &&
				text.startsWith(prefix) &&
				!NON_BMP.test(prefix)
			) {
				// A window wholly inside a kept prefix cannot be new. Keep enough
				// letters on both edges to test any window that crosses the prefix.
				const edge = STRETCH - 1;
				newTexts[index] =
					`${text.slice(0, edge)}\0${text.slice(prefix.length - edge)}`;
			}
		}
		let remaining: string | undefined;
		const kept = () => (remaining ??= keptTexts.join(""));
		const needle = newTexts.join("");
		const anchors = possibleRawAnchors(needle);
		let hasNewWindow: ReturnType<typeof newWindows> | undefined;
		if (needle.split("\0").some((text) => lettersCount(text) >= MIN_PIECE)) {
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
					const raw = piHarmLetters(text);
					const length = lettersCount(raw);
					if (length < MIN_PIECE) continue;
					if (length <= STRETCH) {
						if (needle.includes(raw) && !kept().includes(raw))
							return { kind: "removed-text", size: length, unit: "letters" };
					} else {
						hasNewWindow ??= newWindows(needle, kept());
						if (hasNewWindow(raw))
							return { kind: "removed-text", size: STRETCH, unit: "letters" };
					}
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
