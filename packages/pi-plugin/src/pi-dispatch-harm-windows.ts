const BASE = 31;
const SECOND_BASE = 0x9e3779b1;

type WindowVisitor = (
	hash: number,
	start: number,
	end: number,
	second: number,
) => boolean | undefined;

/** Hashes only reject nonmatches; decisions compare the window text exactly. */
export function piWindowHash(text: string): number {
	let hash = 0;
	for (let index = 0; index < text.length; ) {
		const code = text.codePointAt(index) as number;
		hash = (Math.imul(hash, BASE) + code) | 0;
		index += code > 0xffff ? 2 : 1;
	}
	return hash;
}

export function piWindowFilter(capacity: number): Uint8Array {
	return new Uint8Array(
		1 << Math.max(8, Math.min(22, Math.ceil(Math.log2(capacity * 8)))),
	);
}

/** Visit fixed-size Unicode windows in one pass, without allocating their text. */
export function piVisitWindows(
	text: string,
	width: number,
	onWindow: WindowVisitor,
	fingerprints = false,
	keepRepeated = false,
): boolean {
	let power = 1;
	let secondPower = 1;
	for (let n = 1; n < width; n++) {
		power = Math.imul(power, BASE);
		if (fingerprints) secondPower = Math.imul(secondPower, SECOND_BASE);
	}
	let hash = 0;
	let second = 0;
	let length = 0;
	let start = 0;
	let run = 0;
	let previous = 0;
	for (let end = 0; end < text.length; ) {
		let code = text.charCodeAt(end++);
		if (code >= 0xd800 && code <= 0xdbff) {
			code = text.codePointAt(end - 1) as number;
			if (code > 0xffff) end++;
		}
		if (code === 0) {
			// An unchanged request field separates newly added stretches.
			hash = second = length = run = previous = 0;
			start = end;
			continue;
		}
		if (length === width) {
			let outgoing = text.charCodeAt(start++);
			if (outgoing >= 0xd800 && outgoing <= 0xdbff) {
				outgoing = text.codePointAt(start - 1) as number;
				if (outgoing > 0xffff) start++;
			}
			hash -= Math.imul(outgoing, power);
			if (fingerprints) second -= Math.imul(outgoing, secondPower);
		} else length++;
		hash = (Math.imul(hash, BASE) + code) | 0;
		if (fingerprints) {
			second = (Math.imul(second, SECOND_BASE) + code) | 0;
			run = code === previous ? run + 1 : 1;
			previous = code;
		}
		// A run of the same letter has just one distinct window, regardless
		// of how many times it occurs. The summary check counts copies instead.
		if (
			length === width &&
			(!fingerprints || keepRepeated || run <= width) &&
			onWindow(hash, start, end, second)
		)
			return true;
	}
	return false;
}

function fingerprint(hash: number, second: number): number {
	// Keep 53 bits of two rolling hashes in an exact integer; zero is empty.
	return (hash >>> 0) * 0x200000 + (second & 0x1fffff) + 1;
}

/** Batch short pieces by their first full window, then confirm exact matches. */
export function piFindShortPiece(
	wire: string,
	kept: string,
	pieces: readonly string[],
	width: number,
): string | undefined {
	if (pieces.length <= 8)
		return pieces.find(
			(piece) => wire.includes(piece) && !kept.includes(piece),
		);
	const anchors = new Map<number, Set<string>>();
	for (const piece of pieces) {
		piVisitWindows(
			piece,
			width,
			(hash, _start, _end, second) => {
				const key = fingerprint(hash, second);
				const group = anchors.get(key);
				if (group) group.add(piece);
				else anchors.set(key, new Set([piece]));
				return true;
			},
			true,
		);
	}
	const inWire = new Map<number, Set<string>>();
	const matched = new Set<string>();
	const read = (
		text: string,
		candidates: Map<number, Set<string>>,
		knownKept: boolean,
	) =>
		piVisitWindows(
			text,
			width,
			(hash, start, _end, second) => {
				const key = fingerprint(hash, second);
				const group = candidates.get(key);
				if (!group) return;
				for (const piece of group) {
					if (!text.startsWith(piece, start)) continue;
					group.delete(piece);
					if (knownKept) matched.delete(piece);
					else {
						matched.add(piece);
						const hits = inWire.get(key);
						if (hits) hits.add(piece);
						else inWire.set(key, new Set([piece]));
					}
				}
				if (!group.size) candidates.delete(key);
				return candidates.size === 0;
			},
			true,
			true,
		); // A repeating anchor can have different letters after it.
	read(wire, anchors, false);
	if (matched.size) read(kept, inWire, true);
	return pieces.find((piece) => matched.has(piece));
}

/** Find a window in the request and a removed piece, but not in kept text. */
export function piFindNovelWindow(
	wire: string,
	kept: string,
	removed: string,
	width: number,
): boolean {
	// Index whichever side has fewer windows. A request can be several MB
	// without any overlap at all; no slice of it belongs in a string set.
	const [indexed, probe] =
		wire.length <= removed.length ? [wire, removed] : [removed, wire];
	// Each UTF-16 unit starts at most one window. Size the open-addressed
	// table to keep its load below 80%, with no per-window object or string.
	const capacity = 2 ** Math.ceil(Math.log2(Math.max(8, indexed.length / 0.8)));
	const table = new Float64Array(capacity);
	const mask = capacity - 1;
	const lookup = (hash: number, second: number, key: number): number => {
		let slot = (hash ^ (second & 0x1fffff) ^ (hash >>> 16)) & mask;
		let entry = table[slot];
		while (entry !== 0 && Math.abs(entry) !== key) {
			slot = (slot + 1) & mask;
			entry = table[slot];
		}
		return slot;
	};
	let candidates = 0;
	piVisitWindows(
		indexed,
		width,
		(hash, _start, _end, second) => {
			const key = fingerprint(hash, second);
			const slot = lookup(hash, second, key);
			if (table[slot] === 0) {
				table[slot] = key;
				candidates++;
			}
			return undefined;
		},
		true,
	);
	if (!candidates) return false;
	piVisitWindows(
		kept,
		width,
		(hash, _start, _end, second) => {
			const key = fingerprint(hash, second);
			const slot = lookup(hash, second, key);
			if (table[slot] !== key) return;
			// Mark kept windows without breaking the probe sequence. A rare collision
			// errs toward keeping a window, never toward reporting removed text.
			table[slot] = -key;
			return --candidates === 0;
		},
		true,
	);
	return (
		candidates > 0 &&
		piVisitWindows(
			probe,
			width,
			(hash, start, end, second) => {
				const key = fingerprint(hash, second);
				// Allocate and compare exact text only after both fingerprints match.
				return (
					table[lookup(hash, second, key)] === key &&
					indexed.includes(probe.slice(start, end))
				);
			},
			true,
		)
	);
}
