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
	piFindNovelWindow,
	piFindShortPiece,
	piVisitWindows,
	piWindowFilter,
	piWindowHash,
} from "./pi-dispatch-harm-windows";
import type { PiKiroPlan } from "./pi-dispatch-kiro";

const MIN_PIECE = 40;
const STRETCH = 200;
const MIN_GROWTH_TOKENS = 2_000;
const NON_BMP = /[\uD800-\uDBFF]/;

export type PiDispatchHarm =
	| { kind: "removed-text"; size: number; unit: "letters" | "characters" }
	| { kind: "summary-missing"; size: number; unit: "percent missing" }
	| { kind: "request-larger"; size: number; unit: "estimated tokens" };

/**
 * Read the summary messages Magic Context inserts, not an ordinary tagged user
 * prompt. `end` is the index of the first row after them.
 */
function historyHead(messages: readonly PiHarmPreparedRow[]): {
	texts: string[];
	end: number;
} {
	const texts: string[] = [];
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
		texts.push(text);
	}
	return { texts, end: index + texts.length };
}

/**
 * The parts of a summary message that hold the summarized conversation. Docs
 * and memories in the same message can be far longer, so a lost history would
 * hardly change the coverage of the whole message.
 */
function historyParts(head: string): string[] {
	const parts: string[] = [];
	for (const tag of ["session-history", "new-compartments"]) {
		const from = head.indexOf(`<${tag}>`);
		const to = head.lastIndexOf(`</${tag}>`);
		if (from >= 0 && to > from) parts.push(head.slice(from, to));
	}
	return parts;
}

/** Take out each text of `taken` once. What is left over belongs to something else. */
function without(texts: readonly string[], taken: readonly string[]): string[] {
	const open = new Map<string, number>();
	for (const text of taken) open.set(text, (open.get(text) ?? 0) + 1);
	return texts.filter((text) => {
		const count = open.get(text);
		if (!count) return true;
		open.set(text, count - 1);
		return false;
	});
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
	kiro?: PiKiroPlan;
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
			: piHarmConversation(
					options.payload,
					options.kiro,
					preparedRows.find((row) => row.role === "user")?.visible[0],
				),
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
		const needle = newTexts.join("");
		const anchors = possibleRawAnchors(needle);
		const short: string[] = [];
		const long: { text: string; beforeShort: number }[] = [];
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
					if (length <= STRETCH) short.push(raw);
					else long.push({ text: raw, beforeShort: short.length });
				}
			}
		}
		if (short.length || long.length) {
			const kept = keptTexts.join("");
			const piece = piFindShortPiece(needle, kept, short, MIN_PIECE);
			// Report the first matching removed piece even though short pieces
			// are searched together. Separate long pieces cannot form one window.
			const before = piece ? short.indexOf(piece) : short.length;
			const removed = long
				.filter((entry) => entry.beforeShort <= before)
				.map((entry) => entry.text)
				.join("\0");
			if (removed && piFindNovelWindow(needle, kept, removed, STRETCH))
				return { kind: "removed-text", size: STRETCH, unit: "letters" };
			if (piece)
				return {
					kind: "removed-text",
					size: lettersCount(piece),
					unit: "letters",
				};
		}
	}
	if (options.unknownConversation) return undefined;
	if (!options.knownCursorRoot) {
		const head = historyHead(preparedRows);
		if (head.texts.length) {
			// A later message can quote the summary. It accounts for its own text
			// in the request and must not stand in for a summary that is gone.
			const later = piHarmReadPrepared(preparedRows.slice(head.end)).texts;
			const exactWire = new Set(without(wire.texts, later));
			let conversation: string | undefined;
			for (const text of head.texts) {
				if (exactWire.has(text)) continue;
				conversation ??= without(
					wire.texts.map(letters),
					later.map(letters),
				).join("");
				let coverage = headCoverage(letters(text), conversation);
				for (const part of historyParts(text)) {
					const history = letters(part);
					// A short part falls below the limit with a single masked word.
					if (lettersCount(history) >= STRETCH)
						coverage = Math.min(coverage, headCoverage(history, conversation));
				}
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
