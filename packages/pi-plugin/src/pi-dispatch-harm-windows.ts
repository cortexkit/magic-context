const BASE = 31;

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
	onWindow: (hash: number, start: number, end: number) => boolean | undefined,
	skipRepeated = false,
): boolean {
	let power = 1;
	for (let n = 1; n < width; n++) power = Math.imul(power, BASE);
	let hash = 0;
	let length = 0;
	let start = 0;
	let run = 0;
	let previous = 0;
	for (let end = 0; end < text.length; ) {
		const code = text.codePointAt(end) as number;
		end += code > 0xffff ? 2 : 1;
		if (code === 0) {
			// An unchanged request field separates newly added stretches.
			hash = length = run = previous = 0;
			start = end;
			continue;
		}
		if (length === width) {
			const outgoing = text.codePointAt(start) as number;
			hash -= Math.imul(outgoing, power);
			start += outgoing > 0xffff ? 2 : 1;
		} else length++;
		hash = (Math.imul(hash, BASE) + code) | 0;
		run = code === previous ? run + 1 : 1;
		previous = code;
		// A run of the same letter has just one distinct window, regardless
		// of how many times it occurs. The summary check counts copies instead.
		if (
			length === width &&
			(!skipRepeated || run <= width) &&
			onWindow(hash, start, end)
		)
			return true;
	}
	return false;
}
