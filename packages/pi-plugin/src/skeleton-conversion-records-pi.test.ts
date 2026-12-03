import { afterEach, describe, expect, it } from "bun:test";
import { updateSessionMeta } from "@magic-context/core/features/magic-context/storage";
import {
	arc,
	argsOf,
	CALL,
	codex,
	fixture,
	INPUT,
	type Message,
	marker,
	nativeItem,
	resultOf,
	router,
	runCleanups,
} from "./__tests__/kept-call-fixture";
import { NATIVE_TOOL_REMOVAL_MARKER } from "./native-replay-pi";
import { userMessage } from "./test-utils.test";

afterEach(runCleanups);

// Two passes convert dropped tool rows that already exist: a HARD fold turns
// rows that still serve the older `{"dropped": …}` marker into real-or-absent
// rows, and a subagent's pass that may rebuild the cached prefix retires old
// skeletons into removals.
// Each records a removal only for a pair it removes, with one exception pinned
// at the end of this file. A recorded removal is replayed into the call's
// native history item on every later pass, so a call the conversion keeps in
// place must keep the native input the host gave it.

const LARGE = "const big = 1;\n".repeat(400);

/** The call's native input: function arguments or custom input. */
function nativeInput(messages: Message[], custom: boolean, id = CALL) {
	const item = nativeItem(messages, id);
	return custom ? item?.input : item?.arguments;
}

const realNative = (custom: boolean, input = INPUT) =>
	custom ? input : JSON.stringify({ code: input });

const hosts = [false, true] as const;
const kinds = [false, true] as const;
const label = (omp: boolean, custom: boolean) =>
	`${omp ? "Oh My Pi" : "Pi"}, ${custom ? "custom" : "function"} call`;

describe("a HARD fold's conversion of rows serving the older marker", () => {
	for (const omp of hosts)
		for (const custom of kinds) {
			const options = {
				protectedTags: 0,
				heuristics: { clearReasoningAge: 100 },
			};

			it(`keeps a call with a small input in place and records no removal for it (${label(omp, custom)})`, async () => {
				const sessionId = `fold-small-${omp}-${custom}`;
				const f = fixture(
					sessionId,
					[
						userMessage("run", 1) as Message,
						...arc({ withNative: true, thinking: false, model: codex, custom }),
						userMessage("next", 4) as Message,
					],
					codex,
					options,
					omp,
				);
				await f.pass();
				const tag = f.setDropped(CALL, "truncated");
				await f.pass();
				f.forceFold();
				const folded = await f.pass();
				expect(f.tag().dropMode).toBe("skeleton_real");
				expect(resultOf(folded)).toEqual([
					{ type: "text", text: marker(tag).dropped },
				]);
				expect(nativeInput(folded, custom)).toBe(realNative(custom));
				expect(f.records()).toEqual([]);
				expect(JSON.stringify(await f.pass())).toBe(JSON.stringify(folded));
			});

			it(`keeps a call whose removal would end the request on the assistant turn and records no removal for it (${label(omp, custom)})`, async () => {
				const sessionId = `fold-end-${omp}-${custom}`;
				const f = fixture(
					sessionId,
					[
						userMessage("run", 1) as Message,
						...arc({
							withNative: true,
							thinking: false,
							model: codex,
							custom,
							input: LARGE,
						}),
					],
					codex,
					options,
					omp,
				);
				await f.pass();
				const tag = f.setDropped(CALL, "truncated");
				await f.pass();
				f.forceFold();
				const folded = await f.pass();
				expect(f.tag().dropMode).toBe("skeleton_real");
				expect(resultOf(folded)).toEqual([
					{ type: "text", text: marker(tag).dropped },
				]);
				expect(nativeInput(folded, custom)).toBe(realNative(custom, LARGE));
				expect(f.records()).toEqual([]);
				expect(JSON.stringify(await f.pass())).toBe(JSON.stringify(folded));
			});

			it(`still removes a call with a large input and records its removal (${label(omp, custom)})`, async () => {
				const sessionId = `fold-removed-${omp}-${custom}`;
				const f = fixture(
					sessionId,
					[
						userMessage("run", 1) as Message,
						...arc({
							withNative: true,
							thinking: false,
							model: codex,
							custom,
							input: LARGE,
						}),
						userMessage("next", 4) as Message,
					],
					codex,
					options,
					omp,
				);
				await f.pass();
				f.setDropped(CALL, "truncated");
				await f.pass();
				f.forceFold();
				const folded = await f.pass();
				expect(f.tag().dropMode).toBe("full");
				expect(argsOf(folded)).toBeUndefined();
				expect(f.records()).toEqual([[CALL, NATIVE_TOOL_REMOVAL_MARKER]]);
				expect(JSON.stringify(await f.pass())).toBe(JSON.stringify(folded));
			});
		}
});

describe("a subagent's retirement of old skeletons", () => {
	// Rows inside the newest twenty tool calls stay skeletons; older ones are
	// retired. Twenty newer calls put the first two outside that window.
	const OLD_KEPT = "call-old-kept|fc-old-kept";
	const OLD_REMOVED = "call-old-removed|fc-old-removed";
	const newer = (custom: boolean) =>
		Array.from({ length: 20 }, (_, index) =>
			arc({
				id: `call-new-${index}|fc-new-${index}`,
				time: 10 + index * 2,
				withNative: true,
				thinking: false,
				model: codex,
				custom,
			}),
		).flat();

	for (const omp of hosts)
		for (const custom of kinds)
			it(`keeps an old call that sits beside reasoning in place and records no removal for it, while it retires one that does not (${label(omp, custom)})`, async () => {
				const sessionId = `aged-${omp}-${custom}`;
				const f = fixture(
					sessionId,
					[
						userMessage("run", 1) as Message,
						// The router keeps tool pairs beside reasoning, so this call
						// stays while its message still carries its thinking.
						...arc({
							id: OLD_KEPT,
							time: 2,
							withNative: true,
							thinking: true,
							model: codex,
							custom,
						}),
						...arc({
							id: OLD_REMOVED,
							time: 4,
							withNative: true,
							thinking: false,
							model: codex,
							custom,
						}),
						...newer(custom),
						userMessage("next", 100) as Message,
					],
					router,
					{ protectedTags: 0, heuristics: { clearReasoningAge: 100 } },
					omp,
				);
				updateSessionMeta(f.db, sessionId, { isSubagent: true });
				await f.pass();
				const keptTag = f.setDropped(OLD_KEPT, "skeleton_real");
				f.setDropped(OLD_REMOVED, "skeleton_real");
				await f.pass();
				const retired = await f.pass(90);
				expect(f.permitted()).toBe(true);
				expect(f.tag(OLD_KEPT).dropMode).toBe("skeleton_real");
				expect(f.tag(OLD_REMOVED).dropMode).toBe("full");
				expect(argsOf(retired, OLD_REMOVED)).toBeUndefined();
				expect(resultOf(retired, OLD_KEPT)).toEqual([
					{ type: "text", text: marker(keptTag).dropped },
				]);
				expect(nativeInput(retired, custom, OLD_KEPT)).toBe(realNative(custom));
				const records = new Map(f.records());
				expect(records.get(OLD_REMOVED)).toBe(NATIVE_TOOL_REMOVAL_MARKER);
				expect(records.has(OLD_KEPT)).toBe(false);
				expect(JSON.stringify(await f.pass())).toBe(JSON.stringify(retired));
			});
});

describe("a legacy marker row a subagent's retirement keeps in place", () => {
	// A row that still serves the older `{"dropped": …}` marker and sits beside
	// reasoning is not retired. With no removal recorded for it, the retiring
	// pass (which may change native bytes) gives the call's native item the
	// marker its arguments carry, so both copies of the call agree. A subagent
	// has no history fold, so no later pass converts the row: it keeps that
	// form, byte for byte.
	const newer = (custom: boolean) =>
		Array.from({ length: 20 }, (_, index) =>
			arc({
				id: `call-new-${index}|fc-new-${index}`,
				time: 10 + index * 2,
				withNative: true,
				thinking: false,
				model: codex,
				custom,
			}),
		).flat();
	const history = (custom: boolean) => [
		userMessage("run", 1) as Message,
		...arc({ withNative: true, thinking: true, model: codex, custom }),
		...newer(custom),
		userMessage("next", 100) as Message,
	];
	const options = { protectedTags: 0, heuristics: { clearReasoningAge: 100 } };

	for (const omp of hosts)
		for (const custom of kinds)
			it(`carries the marker in both copies of the call from then on (${label(omp, custom)})`, async () => {
				const sessionId = `kept-marker-subagent-${omp}-${custom}`;
				const f = fixture(sessionId, history(custom), router, options, omp);
				updateSessionMeta(f.db, sessionId, { isSubagent: true });
				await f.pass();
				const tag = f.setDropped(CALL, "truncated");
				await f.pass();
				const markerText = JSON.stringify(marker(tag));
				// A custom item's input is a string; the marker object has none.
				const markerNative = custom ? "" : markerText;
				const retired = await f.pass(90);
				expect(f.permitted()).toBe(true);
				expect(f.tag().dropMode).toBe("truncated");
				expect(argsOf(retired)).toEqual(marker(tag));
				expect(nativeInput(retired, custom)).toBe(markerNative);
				expect(f.records()).toEqual([[CALL, markerText]]);
				const settled = JSON.stringify(await f.pass());
				// A later pass that may rebuild the cached prefix, even with the
				// cached history head gone, keeps
				// the same form in both copies.
				f.forceFold();
				const again = await f.pass(90);
				expect(f.permitted()).toBe(true);
				expect(f.tag().dropMode).toBe("truncated");
				expect(argsOf(again)).toEqual(marker(tag));
				expect(nativeInput(again, custom)).toBe(markerNative);
				expect(JSON.stringify(await f.pass())).toBe(settled);
			});
});

// Known gap, left as it was before kept calls kept their real arguments. A `full`
// row whose removal would leave the request ending on the assistant turn is
// kept in place with its real arguments, but the replay records its removal
// first (buildAggregateTarget's drop() asks canRemove() before it checks the
// conversation end, and the flushed-removal preparation records every `full`
// row without that check). The kept call therefore carries a removal record.
// Its native history item follows its message (a kept call with a recorded
// removal keeps the host's input), but once a new turn follows, any pass, a
// defer pass included, may remove the pair because the removal is already
// recorded. Recording only for a pair that is removed would move that removal
// to a pass that may rebuild the prefix, a cache-timing change for every
// session with such a row, so it is left for a change of its own. This pins
// the record as the release writes it, so a change to it is noticed.
describe("known gap: a full drop kept at the conversation end on a HARD fold still records a removal", () => {
	for (const omp of hosts)
		for (const custom of kinds)
			it(`records the removal as the release does (${label(omp, custom)})`, async () => {
				const sessionId = `fold-full-end-${omp}-${custom}`;
				const f = fixture(
					sessionId,
					[
						userMessage("run", 1) as Message,
						...arc({
							model: codex,
							withNative: true,
							thinking: false,
							custom,
							input: LARGE,
						}),
					],
					codex,
					{ protectedTags: 0, heuristics: { clearReasoningAge: 100 } },
					omp,
				);
				await f.pass();
				const tag = f.setDropped(CALL, "full");
				await f.pass();
				expect(f.records()).toEqual([]);
				f.forceFold();
				const folded = await f.pass();
				expect(f.tag().dropMode).toBe("full");
				expect(argsOf(folded)).toEqual(
					custom ? { input: LARGE } : { code: LARGE },
				);
				expect(resultOf(folded)).toEqual([
					{ type: "text", text: marker(tag).dropped },
				]);
				expect(nativeInput(folded, custom)).toBe(realNative(custom, LARGE));
				expect(f.records()).toEqual([[CALL, NATIVE_TOOL_REMOVAL_MARKER]]);
				expect(JSON.stringify(await f.pass())).toBe(JSON.stringify(folded));
			});
});
