import { expect, test } from "bun:test";
import { appendFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { readJsonLines } from "./json-lines";
import { createE2ETempDir } from "./temp-dir";

test("a line that is still being written is read only once it is complete", () => {
	const path = join(createE2ETempDir("json-lines-"), "trace.jsonl");
	writeFileSync(path, '{"n":1}\n\n{"n":2}\n{"n":');
	expect(readJsonLines(path)).toEqual([{ n: 1 }, { n: 2 }]);
	appendFileSync(path, "3}\n");
	expect(readJsonLines(path)).toEqual([{ n: 1 }, { n: 2 }, { n: 3 }]);
});

test("a file whose first line is still being written has no rows yet", () => {
	const path = join(createE2ETempDir("json-lines-"), "trace.jsonl");
	writeFileSync(path, '{"n":1}');
	expect(readJsonLines(path)).toEqual([]);
});
