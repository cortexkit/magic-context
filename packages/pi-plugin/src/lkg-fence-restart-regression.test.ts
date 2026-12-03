import { expect, test } from "bun:test";
import { resolve } from "node:path";
import { runR2Driver } from "./__tests__/r2-driver-child";

const source = resolve(
	process.env.FENCE_REVIEW_SOURCE ?? resolve(import.meta.dir, "../../.."),
);

for (const seed of [2, 3, 8]) {
	test(`independent no-busy restart regression: Pi held seed ${seed}`, () => {
		const result = runR2Driver({
			source,
			testNamePattern: `Pi held driver seed ${seed}:`,
			testTimeout: 120000,
			env: {
				...process.env,
				OPENCODE_DB: undefined,
				R2_SEEDS: String(seed),
				R2_PASSES: "150",
				BUN_JSC_useOMGJIT: "0",
			},
			timeout: 180000,
		});
		expect(result.stderr).toContain(`Pi held driver seed ${seed}:`);
		expect(result.status, result.stdout + result.stderr).toBe(0);
	}, 180000);
}
