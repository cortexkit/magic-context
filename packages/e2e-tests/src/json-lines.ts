import { readFileSync } from "node:fs";

/**
 * The rows of a JSON-lines file that a running host may still be appending to.
 * A last line without its line break is half-written, so it is left out: it is
 * there on the next read, and parsing it now would throw.
 */
// biome-ignore lint/suspicious/noExplicitAny: callers name the row type when they need one
export function readJsonLines<Row = any>(path: string): Row[] {
	const text = readFileSync(path, "utf8");
	return text
		.slice(0, text.lastIndexOf("\n") + 1)
		.split("\n")
		.filter((line) => line.trim())
		.map((line) => JSON.parse(line) as Row);
}
