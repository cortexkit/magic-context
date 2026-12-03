import { afterEach, expect, test } from "bun:test";
import { spawnSync } from "node:child_process";
import { mkdirSync, writeFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import {
	cleanupTestTempDir,
	createTestTempDirFromPath,
} from "@magic-context/core/shared/test-temp-dir";
import { runR2Driver } from "./__tests__/r2-driver-child";

// The tests that replay the randomized hold-review driver in a child `bun test`
// must run that one file, even when a stale copy of it sits elsewhere under the
// repository root. A build server's checkout can hold other tasks' scratch
// copies of the source tree under the git-ignored `target/scratch/`.

const root = resolve(import.meta.dir, "../../..");
const DECOY_LOADED = "R2_DECOY_COPY_LOADED";
const DECOY_TEST = "r2 decoy copy sentinel";

let decoyFolder: string | undefined;

afterEach(() => {
	if (decoyFolder) cleanupTestTempDir(decoyFolder);
	decoyFolder = undefined;
});

/** Plants a copy of the driver, under its real relative path, below `target/scratch/`. */
function plantDecoy(): string {
	const scratch = join(root, "target/scratch");
	mkdirSync(scratch, { recursive: true });
	decoyFolder = createTestTempDirFromPath(join(scratch, "r2-driver-decoy-"));
	const copy = join(
		decoyFolder,
		"packages/pi-plugin/src/issue-665-hold-review-r2.test.ts",
	);
	mkdirSync(dirname(copy), { recursive: true });
	writeFileSync(
		copy,
		[
			'import { test } from "bun:test";',
			`console.log(${JSON.stringify(DECOY_LOADED)});`,
			`test(${JSON.stringify(DECOY_TEST)}, () => {});`,
			"",
		].join("\n"),
	);
	return copy;
}

function childEnv(): NodeJS.ProcessEnv {
	const env: NodeJS.ProcessEnv = { ...process.env, BUN_JSC_useOMGJIT: "0" };
	delete env.OPENCODE_DB;
	return env;
}

test("a bare relative driver path from the repository root also runs a scratch copy", () => {
	// The control: the invocation the replay tests used before is a filter, so
	// it loads the planted copy. Without this, the next test could pass only
	// because the copy is somewhere Bun never looks.
	plantDecoy();
	const result = spawnSync(
		process.execPath,
		[
			"test",
			"packages/pi-plugin/src/issue-665-hold-review-r2.test.ts",
			"-t",
			DECOY_TEST,
		],
		{
			cwd: root,
			env: childEnv(),
			encoding: "utf8",
			timeout: 60_000,
			windowsHide: true,
		},
	);
	expect(result.error).toBeUndefined();
	expect(result.stdout + result.stderr).toContain(DECOY_LOADED);
}, 90_000);

test("the replay tests' child run loads the real driver and not a scratch copy", () => {
	plantDecoy();
	// The name pattern matches only the copy's test, so the real driver loads
	// and skips every one of its tests instead of replaying seeds.
	const result = runR2Driver({
		testNamePattern: DECOY_TEST,
		testTimeout: 30_000,
		env: childEnv(),
		timeout: 60_000,
	});
	const output = result.stdout + result.stderr;
	expect(result.error).toBeUndefined();
	expect(output).not.toContain(DECOY_LOADED);
	// Bun names each file it loads; with no test left to run it reports
	// "matched 0 tests. Searched 1 file (skipping N tests)".
	expect(output).toContain("src/issue-665-hold-review-r2.test.ts:");
	expect(output).toMatch(/(Searched|across) 1 file\b/);
}, 90_000);
