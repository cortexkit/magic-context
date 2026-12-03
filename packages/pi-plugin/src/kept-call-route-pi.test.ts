import { afterEach, describe, expect, it } from "bun:test";
import {
	arc,
	argsOf,
	codex,
	fixture,
	type Message,
	type Model,
	marker,
	opus,
	router,
	runCleanups,
} from "./__tests__/kept-call-fixture";
import { userMessage } from "./test-utils.test";

afterEach(runCleanups);

// A request to Anthropic's own API keeps the `{"dropped": …}` marker for a
// dropped call kept in place, even when a removal of its pair is recorded;
// every other route sends the arguments the model wrote. The answer depends
// only on the pass's model, so it changes only on a model change.

const hosts = [false, true] as const;
const host = (omp: boolean) => (omp ? "Oh My Pi" : "Pi");
const REAL = { code: "const a = 42;" };

/** A session whose dropped call was removed on Codex, with its removal recorded. */
async function removedOnCodex(sessionId: string, omp: boolean) {
	const f = fixture(
		sessionId,
		[
			userMessage("run", 1) as Message,
			...arc({ model: codex, withNative: true }),
			userMessage("next", 4) as Message,
		],
		codex,
		{},
		omp,
	);
	await f.pass();
	const tag = f.dropRemoved();
	expect(argsOf(await f.pass())).toBeUndefined();
	return { f, tag };
}

describe("a kept dropped call with a recorded removal", () => {
	for (const omp of hosts) {
		it(`keeps the marker on Anthropic's own API, on every pass (${host(omp)})`, async () => {
			const { f, tag } = await removedOnCodex(`route-anthropic-${omp}`, omp);
			const first = await f.pass(0, undefined, opus);
			expect(argsOf(first)).toEqual(marker(tag));
			const deferred = await f.pass(0, undefined, opus);
			expect(f.permitted()).toBe(false);
			expect(JSON.stringify(deferred)).toBe(JSON.stringify(first));
			const rebuilt = await f.pass(90, undefined, opus);
			expect(f.permitted()).toBe(true);
			expect(argsOf(rebuilt)).toEqual(marker(tag));
		});

		it(`keeps the marker when a failed pass falls back to the saved request on Anthropic's own API (${host(omp)})`, async () => {
			// The saved request predates the drop, so the fallback applies the
			// stored drop to it for the first time. On this model, which does not
			// bind its thinking to the prefix, the fallback keeps the call in
			// place (on Opus 5.5 it removes it), which is the case this checks.
			const sonnet: Model = { ...opus, id: "claude-sonnet-4-5" };
			const f = fixture(
				`route-anthropic-fallback-${omp}`,
				[
					userMessage("run", 1) as Message,
					...arc({ model: sonnet }),
					userMessage("next", 4) as Message,
				],
				sonnet,
				{},
				omp,
			);
			await f.pass();
			await f.pass();
			const tag = f.dropRemoved();
			f.failNextAfterPipeline();
			const recovered = await f.pass();
			expect(f.logs.join("\n")).toContain("LKG replay served");
			expect(argsOf(recovered)).toEqual(marker(tag));
		});

		// The pass sees the router or the gateway, not the model it resolves
		// to, so a Claude model behind one gets the arguments.
		const claudeBehind: Array<[string, Model]> = [
			["Pi's router", router],
			[
				"a gateway serving Claude",
				{
					...router,
					id: "anthropic/claude-opus-5-5",
					provider: "openrouter",
					api: "openai-completions",
				},
			],
		];
		for (const [route, model] of claudeBehind)
			it(`is sent with its arguments through ${route} (${host(omp)})`, async () => {
				const { f } = await removedOnCodex(
					`route-${model.provider}-${omp}`,
					omp,
				);
				expect(argsOf(await f.pass(0, undefined, model))).toEqual(REAL);
			});

		it(`changes form only on the passes that switch between Anthropic's own API and the router (${host(omp)})`, async () => {
			const { f, tag } = await removedOnCodex(`route-switch-${omp}`, omp);
			const onRouter = await f.pass(0, undefined, router);
			expect(argsOf(onRouter)).toEqual(REAL);
			expect(JSON.stringify(await f.pass(0, undefined, router))).toBe(
				JSON.stringify(onRouter),
			);

			const onAnthropic = await f.pass(0, undefined, opus);
			expect(f.permitted()).toBe(true);
			expect(argsOf(onAnthropic)).toEqual(marker(tag));
			const anthropicAgain = await f.pass(0, undefined, opus);
			expect(f.permitted()).toBe(false);
			expect(JSON.stringify(anthropicAgain)).toBe(JSON.stringify(onAnthropic));

			const back = await f.pass(0, undefined, router);
			expect(f.permitted()).toBe(true);
			expect(argsOf(back)).toEqual(REAL);
			const routerAgain = await f.pass(0, undefined, router);
			expect(f.permitted()).toBe(false);
			expect(JSON.stringify(routerAgain)).toBe(JSON.stringify(back));
		});
	}
});
