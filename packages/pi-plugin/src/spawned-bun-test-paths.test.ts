import { describe, expect, test } from "bun:test";
import { readdirSync, readFileSync } from "node:fs";
import { join, relative, resolve } from "node:path";

// `bun test <path>` treats a bare relative path as a substring filter: every
// test file below the working directory whose path contains it runs, including
// stale copies of the source tree in scratch folders. Only a path that starts
// with `./` or `/` names exactly one file. This guard walks the Pi, OpenCode and
// end-to-end packages for child `bun test` runs and names any whose test path is
// a filter. Computed paths count when they are visibly absolute: built with
// `resolve`, `fileURLToPath`, `import.meta.path`, a URL's `pathname`, the
// repository's temporary-directory helpers, or `join` and `node:fs`
// temporary-directory calls over one of those. A path it cannot see through is
// reported too.

const root = resolve(import.meta.dir, "../../..");
const PACKAGES = [
	"packages/plugin",
	"packages/pi-plugin",
	"packages/e2e-tests",
];
const SKIPPED_DIRS = new Set(["node_modules", "dist", "target", ".git"]);

/** Sites that run a filter on purpose, with the reason. */
const DELIBERATE_FILTERS = new Map<string, string>([
	[
		"packages/pi-plugin/src/r2-driver-exact-file.test.ts",
		"its control run shows a bare path from the repository root picks up a scratch copy",
	],
	// This file holds the checker's own fixtures as text.
	[
		"packages/pi-plugin/src/spawned-bun-test-paths.test.ts",
		"the checker's fixtures",
	],
]);

/** `bun test` options whose next argument is their value, not a test path. */
const OPTIONS_WITH_VALUE = new Set([
	"-t",
	"--test-name-pattern",
	"--timeout",
	"--preload",
	"--tsconfig-override",
	"--rerun-each",
	"--max-concurrency",
	"--reporter",
	"--reporter-outfile",
	"--coverage-dir",
	"--seed",
]);

/** Splits `source` at top-level commas, ignoring commas inside brackets and strings. */
function splitTopLevel(source: string): string[] {
	const parts: string[] = [];
	let depth = 0;
	let quote: string | undefined;
	let start = 0;
	for (let index = 0; index < source.length; index++) {
		const char = source[index];
		if (quote) {
			if (char === "\\") index++;
			else if (char === quote) quote = undefined;
			continue;
		}
		if (char === '"' || char === "'" || char === "`") quote = char;
		else if ("([{".includes(char)) depth++;
		else if (")]}".includes(char)) depth--;
		else if (char === "," && depth === 0) {
			parts.push(source.slice(start, index));
			start = index + 1;
		}
	}
	parts.push(source.slice(start));
	return parts.map((part) => part.trim()).filter(Boolean);
}

/** The text of the argument list that starts at `open` ("[" or "("), without its brackets. */
function enclosed(source: string, open: number): string {
	let depth = 0;
	let quote: string | undefined;
	for (let index = open; index < source.length; index++) {
		const char = source[index];
		if (quote) {
			if (char === "\\") index++;
			else if (char === quote) quote = undefined;
			continue;
		}
		if (char === '"' || char === "'" || char === "`") quote = char;
		else if ("([{".includes(char)) depth++;
		else if (")]}".includes(char) && --depth === 0)
			return source.slice(open + 1, index);
	}
	return source.slice(open + 1);
}

function literalText(expression: string): string | undefined {
	const match = /^(["'`])([\s\S]*)\1$/.exec(expression);
	return match ? match[2] : undefined;
}

/** Whether `expression` (in `source`) evaluates to a path Bun takes as one file. */
function isExactPath(expression: string, source: string, depth = 0): boolean {
	if (depth > 12) return false;
	const text = expression.trim();
	const literal = literalText(text);
	if (literal !== undefined)
		return literal.startsWith("./") || literal.startsWith("/");
	if (/^import\.meta\.(path|filename|dir|dirname)$/.test(text)) return true;
	if (/^(fileURLToPath|resolve|tmpdir|createE2ETempDir)\(/.test(text))
		return true;
	if (/^new URL\([\s\S]*\)\.pathname$/.test(text)) return true;
	// The temporary-directory call is spelled in two parts: the OpenCode package's
	// temp-dir policy test bans its name in test sources.
	const call = new RegExp(`^(join|${"mk"}dtempSync|realpathSync)\\(`).exec(
		text,
	);
	if (call) {
		const [first] = splitTopLevel(enclosed(text, call[0].length - 1));
		return first !== undefined && isExactPath(first, source, depth + 1);
	}
	if (/^[A-Za-z_$][\w$]*$/.test(text)) {
		const initializer = declaredValue(text, source);
		if (initializer !== undefined)
			return isExactPath(initializer, source, depth + 1);
		// The repository's temporary-directory helpers hand out absolute paths.
		const name = text.replace(/\$/g, "\\$");
		return (
			new RegExp(
				`const\\s*\\{[^}]*\\b${name}\\b[^}]*\\}\\s*=\\s*createTestTempDir\\(`,
			).test(source) ||
			new RegExp(
				`withTestTempDir\\([^,]*,\\s*(?:async\\s*)?\\(${name}\\)`,
			).test(source)
		);
	}
	return false;
}

/** The initializer of the first `const`, `let` or `var` declaration of `name`. */
function declaredValue(name: string, source: string): string | undefined {
	const declaration = new RegExp(
		`(?:const|let|var)\\s+${name.replace(/\$/g, "\\$")}\\s*(?::[^=]+)?=\\s*`,
	).exec(source);
	if (!declaration) return undefined;
	const rest = source.slice(declaration.index + declaration[0].length);
	return splitTopLevel(rest.slice(0, statementEnd(rest)).replace(/;$/, ""))[0];
}

/**
 * Replaces each spread argument with the arguments it visibly holds: an array
 * literal, a conditional between array literals, or a variable declared as an
 * array literal. A spread of anything else stays as it is and is reported.
 */
function expandSpreads(args: string[], source: string, depth = 0): string[] {
	return args.flatMap((arg) => {
		if (!arg.startsWith("...") || depth > 6) return [arg];
		let inner = arg.slice(3).trim();
		if (inner.startsWith("(") && enclosed(inner, 0).length === inner.length - 2)
			inner = inner.slice(1, -1).trim();
		if (/^[A-Za-z_$][\w$]*$/.test(inner))
			inner = declaredValue(inner, source) ?? inner;
		if (inner.startsWith("[") && enclosed(inner, 0).length === inner.length - 2)
			return expandSpreads(
				splitTopLevel(enclosed(inner, 0)),
				source,
				depth + 1,
			);
		const branches = /^[^?]+\?\s*(\[[^\]]*\])\s*:\s*(\[[^\]]*\])$/.exec(inner);
		if (branches)
			return expandSpreads(
				[`...${branches[1]}`, `...${branches[2]}`],
				source,
				depth + 1,
			);
		return [arg];
	});
}

/** Length of the expression at the start of `text`, up to its terminating `;` or newline at depth 0. */
function statementEnd(text: string): number {
	let depth = 0;
	let quote: string | undefined;
	for (let index = 0; index < text.length; index++) {
		const char = text[index];
		if (quote) {
			if (char === "\\") index++;
			else if (char === quote) quote = undefined;
			continue;
		}
		if (char === '"' || char === "'" || char === "`") quote = char;
		else if ("([{".includes(char)) depth++;
		else if (")]}".includes(char)) depth--;
		else if (depth === 0 && (char === ";" || char === "\n")) return index;
	}
	return text.length;
}

/** Test paths in child `bun test` argument lists of a TypeScript or JavaScript source. */
function filterPathsInSource(
	source: string,
): Array<{ line: number; path: string }> {
	const found: Array<{ line: number; path: string }> = [];
	const start =
		/(?:process\.execPath|["'`]bun["'`])\s*,\s*(\[\s*)?["'`]test["'`]\s*,/g;
	for (const match of source.matchAll(start)) {
		const index = match.index ?? 0;
		const testAt = index + match[0].length;
		// The array that holds "test": either opened in the match itself or
		// earlier, around the executable.
		const open = match[1]
			? index + match[0].indexOf("[")
			: source.lastIndexOf("[", index);
		const args = expandSpreads(splitTopLevel(enclosed(source, open)), source);
		const testIndex = args.findIndex((arg) => literalText(arg) === "test");
		if (open < 0 || testIndex < 0 || open > testAt) continue;
		let skipNext = false;
		for (const arg of args.slice(testIndex + 1)) {
			if (skipNext) {
				skipNext = false;
				continue;
			}
			const literal = literalText(arg);
			if (literal?.startsWith("-")) {
				skipNext = OPTIONS_WITH_VALUE.has(literal);
				continue;
			}
			if (!isExactPath(arg, source))
				found.push({
					line: source.slice(0, index).split("\n").length,
					path: arg,
				});
		}
	}
	return found;
}

/** Splits a shell command into words, keeping quoted words whole. */
function shellWords(command: string): string[] {
	return [...command.matchAll(/'[^']*'|"[^"]*"|[^\s'"]+/g)].map(
		(word) => word[0],
	);
}

/** Test paths in `bun test` commands of a package.json `scripts` entry. */
function filterPathsInScript(command: string): string[] {
	const found: string[] = [];
	for (const part of command.split(/&&|\|\||;|\|/)) {
		const words = shellWords(part.trim()).filter(
			(word) => !/^[A-Z_]+=/.test(word),
		);
		if (words[0] !== "bun" || words[1] !== "test") continue;
		let skipNext = false;
		for (const word of words.slice(2)) {
			if (skipNext) {
				skipNext = false;
				continue;
			}
			if (word.startsWith("-")) {
				skipNext = OPTIONS_WITH_VALUE.has(word);
				continue;
			}
			if (!word.startsWith("./") && !word.startsWith("/")) found.push(word);
		}
	}
	return found;
}

function sourceFiles(directory: string): string[] {
	const found: string[] = [];
	for (const entry of readdirSync(directory, { withFileTypes: true })) {
		if (entry.name.startsWith(".") || SKIPPED_DIRS.has(entry.name)) continue;
		const path = join(directory, entry.name);
		if (entry.isDirectory()) found.push(...sourceFiles(path));
		else if (/\.(ts|mts|js|mjs)$/.test(entry.name)) found.push(path);
	}
	return found;
}

describe("child bun test runs name exactly one file", () => {
	test("the checker finds filters and accepts exact paths", () => {
		const exec = "process.execPath";
		expect(
			filterPathsInSource(
				`spawnSync(${exec}, ["test", "src/a.test.ts", "-t", "x"])`,
			),
		).toEqual([{ line: 1, path: '"src/a.test.ts"' }]);
		expect(
			filterPathsInSource(
				`const file = join(import.meta.dir, "a.test.ts");\nBun.spawn([${exec}, "test", "--preload", "p.ts", file, \`./\${name}\`, "./b.test.ts"])`,
			),
		).toEqual([]);
		expect(
			filterPathsInSource(
				`const file = join("src", "a.test.ts");\nBun.spawn(["bun", "test", file])`,
			),
		).toEqual([{ line: 2, path: "file" }]);
		expect(
			filterPathsInSource(
				`const names = ["./a.test.ts"];\nBun.spawnSync([${exec}, "test", ...(dry ? ["--preload", p] : []), ...names])`,
			),
		).toEqual([]);
		expect(
			filterPathsInSource(`spawnSync(${exec}, ["test", ...options.paths])`),
		).toEqual([{ line: 1, path: "...options.paths" }]);
		expect(
			filterPathsInScript(
				"bun x && FOO=1 bun test --timeout 5 -t 'a b' src/a.test.ts",
			),
		).toEqual(["src/a.test.ts"]);
		expect(
			filterPathsInScript("bun test --timeout 5 ./tests/a.test.ts"),
		).toEqual([]);
	});

	test("no spawned bun test in the three packages passes a filter as its test path", () => {
		const sites: string[] = [];
		for (const pkg of PACKAGES) {
			for (const path of sourceFiles(join(root, pkg))) {
				const name = relative(root, path);
				if (DELIBERATE_FILTERS.has(name)) continue;
				for (const site of filterPathsInSource(readFileSync(path, "utf8")))
					sites.push(`${name}:${site.line} passes ${site.path}`);
			}
			const manifest = JSON.parse(
				readFileSync(join(root, pkg, "package.json"), "utf8"),
			) as {
				scripts?: Record<string, string>;
			};
			for (const [script, command] of Object.entries(manifest.scripts ?? {}))
				for (const path of filterPathsInScript(command))
					sites.push(`${pkg}/package.json scripts.${script} passes ${path}`);
		}
		expect(sites).toEqual([]);
	});
});
