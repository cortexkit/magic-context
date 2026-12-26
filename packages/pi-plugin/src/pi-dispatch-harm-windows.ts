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
			(!fingerprints || run <= width) &&
			onWindow(hash, start, end, second)
		)
			return true;
	}
	return false;
}

/** Visit only request windows whose fingerprints aren't in the prepared conversation. */
export function piVisitNovelWindows(
	kept: string,
	wire: string,
	width: number,
	onNovel: WindowVisitor,
): void {
	// Each UTF-16 unit starts at most one window. Size the open-addressed
	// table to keep its load below 80%, with no per-window object or string.
	const capacity = 2 ** Math.ceil(Math.log2(Math.max(8, kept.length / 0.8)));
	const table = new Float64Array(capacity);
	const mask = capacity - 1;
	const lookup = (hash: number, second: number, insert: boolean): boolean => {
		// Pack 32 bits of one rolling hash and 21 of the other into an exact
		// integer. Zero is reserved for empty slots. A rare collision counts
		// as kept; a window that really looks new is still compared exactly.
		const lower = second & 0x1fffff;
		const fingerprint = (hash >>> 0) * 0x200000 + lower + 1;
		let slot = (hash ^ lower ^ (hash >>> 16)) & mask;
		let entry = table[slot];
		while (entry !== 0 && entry !== fingerprint) {
			slot = (slot + 1) & mask;
			entry = table[slot];
		}
		if (insert && entry === 0) table[slot] = fingerprint;
		return entry !== 0;
	};
	piVisitWindows(
		kept,
		width,
		(hash, _start, _end, second) => {
			lookup(hash, second, true);
			return undefined;
		},
		true,
	);
	piVisitWindows(
		wire,
		width,
		(hash, start, end, second) => {
			if (!lookup(hash, second, false))
				return onNovel(hash, start, end, second);
		},
		true,
	);
}
