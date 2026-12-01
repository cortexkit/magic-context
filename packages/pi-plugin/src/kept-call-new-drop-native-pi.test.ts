import { afterEach, describe, expect, it } from "bun:test";
import { queuePendingOp } from "@magic-context/core/features/magic-context/storage";
import * as nativeReplay from "@magic-context/core/features/magic-context/storage-native-replay";
import {
	arc,
	argsOf,
	CALL,
	codex,
	fixture,
	INPUT,
	type Message,
	type Model,
	marker,
	nativeItem,
	opus,
	resultOf,
	router,
	runCleanups,
} from "./__tests__/kept-call-fixture";
import { NATIVE_TOOL_REMOVAL_MARKER } from "./native-replay-pi";
import { userMessage } from "./test-utils.test";

afterEach(runCleanups);

// A new drop either removes a tool call with its result or keeps the call in
// place with its real arguments. A removal is recorded for the call so later
// passes keep removing it, and the native history item of a call with a
// recorded removal is replayed in the removed form. So only a pair the drop
// removes may have its removal recorded; a call the drop keeps must keep the
// native input the host gave it.

const anthropic: Model = { ...opus, id: "claude-sonnet-4-5" };

/** The call's native input: function arguments or custom input. */
function nativeInput(messages: Message[], custom: boolean) {
	const item = nativeItem(messages);
	return custom ? item?.input : item?.arguments;
}

describe("a new drop records a removal only for a pair it removes", () => {
	for (const omp of [false, true])
		for (const model of [codex, anthropic, router])
			for (const custom of [false, true])
				it(`a queued drop kept as a skeleton keeps the host's native input on application and the next defer (${omp ? "Oh My Pi" : "Pi"}, ${model.api}, ${custom ? "custom" : "function"} call)`, async () => {
					const sessionId = `new-drop-kept-${omp}-${model.api}-${custom}`;
					const f = fixture(
						sessionId,
						[
							userMessage("run", 1) as Message,
							...arc({
								withNative: true,
								thinking: false,
								model: codex,
								custom,
								output: "long unique output ".repeat(1500),
							}),
							userMessage("next", 4) as Message,
						],
						model,
						{ protectedTags: 0, heuristics: { clearReasoningAge: 100 } },
						omp,
					);
					await f.pass();
					const tag = f.tag().tagNumber;
					expect(f.tag().status).toBe("active");
					queuePendingOp(f.db, sessionId, tag, "drop");
					const applied = await f.pass(90);
					expect(f.permitted()).toBe(true);
					expect(f.tag().dropMode).toBe("skeleton_real");
					const next = await f.pass();
					expect(f.permitted()).toBe(false);
					const input = custom ? INPUT : JSON.stringify({ code: INPUT });
					for (const served of [applied, next]) {
						expect(argsOf(served)).toEqual(
							custom ? { input: INPUT } : { code: INPUT },
						);
						expect(resultOf(served)).toEqual([
							{ type: "text", text: marker(tag).dropped },
						]);
						expect(nativeInput(served, custom)).toBe(input);
					}
					expect(
						nativeReplay.getNativeToolInputs(f.db, sessionId).get(CALL),
					).toBeUndefined();
				});

	it("a queued drop kept because its removal would end the request on the assistant turn records no removal", async () => {
		const sessionId = "new-drop-kept-at-end";
		const f = fixture(
			sessionId,
			[
				userMessage("run", 1) as Message,
				...arc({
					withNative: true,
					thinking: false,
					model: codex,
					input: "const big = 1;\n".repeat(400),
					output: "long unique output ".repeat(1500),
				}),
			],
			codex,
			{ protectedTags: 0, heuristics: { clearReasoningAge: 100 } },
		);
		await f.pass();
		const tag = f.tag().tagNumber;
		queuePendingOp(f.db, sessionId, tag, "drop");
		const applied = await f.pass(90);
		expect(f.permitted()).toBe(true);
		expect(f.tag().dropMode).toBe("skeleton_real");
		expect(resultOf(applied)).toEqual([
			{ type: "text", text: marker(tag).dropped },
		]);
		expect(nativeInput(applied, false)).toBe(
			JSON.stringify({ code: "const big = 1;\n".repeat(400) }),
		);
		expect(
			nativeReplay.getNativeToolInputs(f.db, sessionId).get(CALL),
		).toBeUndefined();
	});

	for (const custom of [false, true])
		it(`a queued drop that removes the pair still records its removal (${custom ? "custom" : "function"} call)`, async () => {
			const sessionId = `new-drop-removed-${custom}`;
			const big = "const big = 1;\n".repeat(400);
			const f = fixture(
				sessionId,
				[
					userMessage("run", 1) as Message,
					...arc({
						withNative: true,
						thinking: false,
						model: codex,
						custom,
						input: big,
						output: "long unique output ".repeat(1500),
					}),
					userMessage("next", 4) as Message,
				],
				codex,
				{ protectedTags: 0, heuristics: { clearReasoningAge: 100 } },
			);
			await f.pass();
			const tag = f.tag().tagNumber;
			queuePendingOp(f.db, sessionId, tag, "drop");
			const applied = await f.pass(90);
			expect(f.permitted()).toBe(true);
			expect(f.tag()).toMatchObject({ status: "dropped", dropMode: "full" });
			expect(argsOf(applied)).toBeUndefined();
			expect(nativeReplay.getNativeToolInputs(f.db, sessionId).get(CALL)).toBe(
				NATIVE_TOOL_REMOVAL_MARKER,
			);
			expect(JSON.stringify(await f.pass())).toBe(JSON.stringify(applied));
		});
});

describe("rows that already hold a removal record replay as before", () => {
	for (const custom of [false, true])
		it(`a kept skeleton whose call holds a removal record replays the same bytes on defer, across a restart (${custom ? "custom" : "function"} call)`, async () => {
			const sessionId = `old-skeleton-record-${custom}`;
			const f = fixture(
				sessionId,
				[
					userMessage("run", 1) as Message,
					...arc({
						withNative: true,
						thinking: false,
						model: codex,
						custom,
						output: "long unique output ".repeat(1500),
					}),
					userMessage("next", 4) as Message,
				],
				router,
				{ protectedTags: 0, heuristics: { clearReasoningAge: 100 } },
			);
			await f.pass();
			const tag = f.tag().tagNumber;
			queuePendingOp(f.db, sessionId, tag, "drop");
			await f.pass(90);
			expect(f.tag().dropMode).toBe("skeleton_real");
			// What an earlier release stored for such a row: a removal record
			// for the call it kept.
			nativeReplay.saveNativeToolInputs(
				f.db,
				sessionId,
				new Map([[CALL, NATIVE_TOOL_REMOVAL_MARKER]]),
			);
			const served = await f.pass();
			expect(f.permitted()).toBe(false);
			expect(argsOf(served)).toEqual(
				custom ? { input: INPUT } : { code: INPUT },
			);
			expect(nativeInput(served, custom)).toBe(
				custom ? "" : NATIVE_TOOL_REMOVAL_MARKER,
			);
			f.restart();
			const restarted = await f.pass();
			expect(f.permitted()).toBe(false);
			expect(JSON.stringify(restarted)).toBe(JSON.stringify(served));
			expect(nativeReplay.getNativeToolInputs(f.db, sessionId).get(CALL)).toBe(
				NATIVE_TOOL_REMOVAL_MARKER,
			);
		});

	it("an active call holding a removal record from an emergency measurement replays the same bytes on defer, across a restart", async () => {
		const sessionId = "old-active-record";
		const f = fixture(
			sessionId,
			[
				userMessage("run", 1) as Message,
				...arc({ model: codex, thinking: false, withNative: true }),
				userMessage("next", 4) as Message,
			],
			codex,
			{ protectedTags: 100 },
			true,
		);
		const raw = await f.pass();
		expect(nativeItem(raw)?.arguments).toBe(JSON.stringify({ code: INPUT }));
		nativeReplay.saveNativeToolInputs(
			f.db,
			sessionId,
			new Map([[CALL, NATIVE_TOOL_REMOVAL_MARKER]]),
		);
		const recorded = await f.pass();
		f.restart();
		const defer = await f.pass();
		expect(f.permitted()).toBe(false);
		expect(f.tag().status).toBe("active");
		expect(argsOf(defer)).toEqual({ code: INPUT });
		expect(JSON.stringify(defer)).toBe(JSON.stringify(recorded));
		expect(nativeItem(defer)?.arguments).toBe(NATIVE_TOOL_REMOVAL_MARKER);
	});
});
