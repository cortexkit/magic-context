import { type SpawnSyncReturns, spawnSync } from "node:child_process";
import { join, resolve } from "node:path";

/**
 * The randomized hold-review driver, named so Bun runs exactly this file.
 *
 * Bun treats a bare relative path given to `bun test` as a substring filter:
 * every test file whose path contains it runs. Scratch copies of the source
 * tree (for example under a checkout's git-ignored `target/scratch/`) then run
 * too and fail on their own missing modules. A path starting with `./` names
 * one file.
 */
export const R2_DRIVER = "./src/issue-665-hold-review-r2.test.ts";

/**
 * Runs the driver in a child `bun test` from the Pi package directory, the way
 * the Pi suite runs it: Pi's bunfig preload applies, and the preload's
 * end-of-run scan for leaked stores covers this package only, not scratch
 * trees elsewhere under the repository root.
 *
 * `source` is a repository root holding the driver; it defaults to this
 * checkout. `preload` is an extra Bun preload, `testNamePattern` selects the
 * driver's tests and `testTimeout` is Bun's per-test timeout in milliseconds.
 */
export function runR2Driver(options: {
	source?: string;
	preload?: string;
	testNamePattern: string;
	testTimeout: number;
	env: NodeJS.ProcessEnv;
	timeout: number;
}): SpawnSyncReturns<string> {
	const source = options.source ?? resolve(import.meta.dir, "../../../..");
	return spawnSync(
		process.execPath,
		[
			"test",
			...(options.preload ? ["--preload", options.preload] : []),
			R2_DRIVER,
			"-t",
			options.testNamePattern,
			"--timeout",
			String(options.testTimeout),
		],
		{
			cwd: join(source, "packages/pi-plugin"),
			env: options.env,
			encoding: "utf8",
			timeout: options.timeout,
			windowsHide: true,
		},
	);
}
