import { afterEach, expect, test } from "bun:test";
import {
	_resetFreeTierNoticesForTesting,
	reportFreeTierRefusal,
} from "@magic-context/core/shared/free-tier-notice";
import { bindFreeTierNotice } from "./free-tier-notice";

afterEach(() => _resetFreeTierNoticesForTesting());

test("Pi shows a free-tier refusal once through its notify warning", () => {
	const shown: Array<[string, string]> = [];
	bindFreeTierNotice({
		hasUI: true,
		ui: { notify: (message, level) => shown.push([message, level]) },
	});

	expect(reportFreeTierRefusal("opencode/free", "historian", "pi")).toBe(true);
	expect(reportFreeTierRefusal("opencode/free", "dreamer", "pi")).toBe(false);

	expect(shown).toEqual([
		[
			"Magic Context: free model refused background work. opencode/free refuses Magic Context's background work on its free tier. When it refuses, Magic Context moves on to the next model in your chain, or stops the run if none is left. To avoid this, set a different model for summaries (`historian.pi.model`) and nightly tasks (`dreamer.pi.model`) in magic-context.jsonc.",
			"warning",
		],
	]);
});

test("Oh My Pi names its own setting keys", () => {
	const shown: string[] = [];
	bindFreeTierNotice({
		hasUI: true,
		ui: { notify: (message) => shown.push(message) },
	});
	reportFreeTierRefusal("opencode/free", "dreamer", "omp");
	expect(shown[0]).toContain(
		"summaries (`historian.omp.model`) and nightly tasks (`dreamer.omp.model`)",
	);
});

test("Pi without an interactive UI keeps the refusal in the log only", () => {
	const shown: string[] = [];
	const ui = { notify: (message: string) => shown.push(message) };
	bindFreeTierNotice({ hasUI: false, ui });
	expect(reportFreeTierRefusal("opencode/free", "historian", "pi")).toBe(false);
	expect(shown).toEqual([]);

	// A later session with a UI still gets the notice once.
	bindFreeTierNotice({ hasUI: true, ui });
	expect(reportFreeTierRefusal("opencode/free", "historian", "pi")).toBe(true);
	expect(shown).toHaveLength(1);
});
