import { afterEach, describe, expect, it } from "bun:test";
import {
	getTagsBySession,
	updateSessionMeta,
} from "@magic-context/core/features/magic-context/storage";
import { getNativeToolInputs } from "@magic-context/core/features/magic-context/storage-native-replay";
import { resetLkgSlotsForTest } from "@magic-context/core/hooks/magic-context/lkg-slot";
import {
	_resetHarnessForTesting,
	setHarness,
} from "@magic-context/core/shared/harness";
import {
	__test,
	clearContextHandlerSession,
	registerPiContextHandler,
} from "./context-handler";
import { NATIVE_TOOL_REMOVAL_MARKER } from "./native-replay-pi";
import {
	authorizePiToolRemoval,
	probePiToolRemoval,
	withPiToolRemovalBatch,
} from "./native-replay-state-pi";
import { __setPiHarnessKindForTesting } from "./pi-harness-kind";
import {
	assistantMessage,
	createFakePi,
	createTestDb,
	fakeContext,
	toolResultMessage,
	userMessage,
} from "./test-utils.test";

// The emergency drop measures every active tool call to choose which to drop.
// Measuring must not record a removal for a call it then leaves in place:
// later passes replay a recorded removal into the call's native history item,
// so a call still in the request would carry the removal record as its input.

const codex = {
	id: "sol",
	provider: "openai-codex",
	api: "openai-codex-responses",
	contextWindow: 100_000,
	maxTokens: 4096,
};
const INPUT = "const a = 42;";

type Message = Record<string, unknown>;

function arc(
	id: string,
	time: number,
	output: string,
	custom: boolean,
): Message[] {
	const [callId, itemId] = id.split("|");
	const args = custom ? { input: INPUT } : { code: INPUT };
	const item = custom
		? {
				type: "custom_tool_call",
				id: itemId,
				call_id: callId,
				name: "codemode",
				input: INPUT,
			}
		: {
				type: "function_call",
				id: itemId,
				call_id: callId,
				name: "codemode",
				arguments: JSON.stringify(args),
			};
	return [
		assistantMessage("calling", time, {
			api: codex.api,
			provider: codex.provider,
			model: codex.id,
			content: [
				{ type: "text", text: "calling" },
				{ type: "toolCall", id, name: "codemode", arguments: args },
			],
			providerPayload: {
				type: "openaiResponsesHistory",
				provider: codex.provider,
				dt: true,
				items: [item],
			},
		}) as Message,
		toolResultMessage(id, output, time + 1) as Message,
	];
}

const cleanups: Array<() => void> = [];
afterEach(() => {
	for (const cleanup of cleanups.splice(0)) cleanup();
});

function fixture(
	sessionId: string,
	messages: Message[],
	options: Record<string, unknown>,
	omp: boolean,
) {
	_resetHarnessForTesting();
	const db = createTestDb();
	if (omp) {
		_resetHarnessForTesting();
		setHarness("omp");
		__setPiHarnessKindForTesting("omp");
	}
	const fake = createFakePi();
	const results: { prefixBustPermitted: boolean }[] = [];
	const restoreResults = __test.setPipelineResultObserverForTests(
		(observed, result) => {
			if (observed === sessionId) results.push(result);
		},
	);
	Object.assign(fake.pi, { getAllTools: () => [] });
	registerPiContextHandler(
		fake.pi as never,
		{
			db,
			injection: { injectionBudgetTokens: 10_000 },
			scheduler: { executeThresholdPercentage: 80 },
			...options,
		} as never,
	);
	cleanups.push(() => {
		restoreResults();
		clearContextHandlerSession(sessionId);
		resetLkgSlotsForTest();
		db.close();
		__setPiHarnessKindForTesting(undefined);
		_resetHarnessForTesting();
	});
	const pass = async (percent: number) => {
		updateSessionMeta(db, sessionId, {
			lastResponseTime: Date.now(),
			cacheTtl: "59m",
			lastContextPercentage: percent,
			lastInputTokens: percent * 1000,
		});
		const fresh = structuredClone(messages);
		const ctx = fakeContext(
			sessionId,
			process.cwd(),
			fresh.map((message) => `entry-${message.timestamp}`),
			fresh as never,
		);
		const branch = ctx.sessionManager.getBranch().map((entry, index, all) => ({
			...entry,
			parentId: all[index - 1]?.id ?? null,
		}));
		Object.assign(ctx.sessionManager, {
			getBranch: () => branch,
			getEntry: (id: string) => branch.find((entry) => entry.id === id),
		});
		Object.assign(ctx, {
			model: codex,
			getSystemPrompt: () => "complete synthetic system",
			getContextUsage: () => ({
				percent,
				tokens: percent * 1000,
				contextWindow: codex.contextWindow,
			}),
		});
		const handler = fake.handlers.get("context") as (
			event: unknown,
			ctx: unknown,
		) => Promise<{ messages: Message[] } | undefined>;
		const result = await handler({ messages: fresh }, ctx);
		await new Promise<void>((resolve) => setImmediate(resolve));
		if (!result) throw new Error("Missing context result");
		return result.messages;
	};
	const toolTags = () =>
		getTagsBySession(db, sessionId).filter((tag) => tag.type === "tool");
	return {
		db,
		pass,
		toolTags,
		permitted: () => results.at(-1)?.prefixBustPermitted,
		savedInputs: () => getNativeToolInputs(db, sessionId),
	};
}

function nativeItem(messages: Message[], id: string): Message | undefined {
	for (const message of messages) {
		const payload = message.providerPayload as
			| { type?: unknown; items?: Message[] }
			| undefined;
		if (payload?.type !== "openaiResponsesHistory" || !payload.items) continue;
		const item = payload.items.find(
			(entry) => entry.call_id === id.split("|")[0],
		);
		if (item) return item;
	}
	return undefined;
}

function hasCall(messages: Message[], id: string): boolean {
	return messages.some(
		(message) =>
			message.role === "assistant" &&
			Array.isArray(message.content) &&
			(message.content as Message[]).some(
				(part) => part.type === "toolCall" && part.id === id,
			),
	);
}

for (const omp of [false, true]) {
	const harness = omp ? "Oh My Pi" : "Pi";
	describe(`emergency drop measurement (${harness})`, () => {
		for (const custom of [false, true])
			it(`emergency measurements must not change active ${custom ? "custom" : "function"} inputs`, async () => {
				const id = "call-a|fc-a";
				const f = fixture(
					`emergency-unselected-${omp}-${custom}`,
					[
						userMessage("run", 1) as Message,
						...arc(id, 2, "x", custom),
						userMessage("next", 4) as Message,
					],
					{ protectedTags: 100, heuristics: { clearReasoningAge: 100 } },
					omp,
				);
				const before = await f.pass(0);
				expect(f.toolTags()[0]?.status).toBe("active");
				expect(nativeItem(before, id)?.[custom ? "input" : "arguments"]).toBe(
					custom ? INPUT : JSON.stringify({ code: INPUT }),
				);
				const after = await f.pass(90);
				expect(f.permitted()).toBe(true);
				expect(f.toolTags()[0]?.status).toBe("active");
				expect(f.savedInputs().has(id)).toBe(false);
				expect(nativeItem(after, id)).toEqual(nativeItem(before, id));
			});

		const selectionScenario = async (
			custom: boolean,
			name: string,
			percent: number,
		) => {
			const ids = Array.from(
				{ length: 12 },
				(_, index) => `call-${index}|fc-${index}`,
			);
			const messages: Message[] = [userMessage("run", 1) as Message];
			for (const [index, id] of ids.entries())
				messages.push(
					...arc(
						id,
						10 + index * 2,
						`large output ${index} `.repeat(1500),
						custom,
					),
				);
			messages.push(userMessage("next", 100) as Message);
			const f = fixture(
				`emergency-${name}-${omp}-${custom}-${percent}`,
				messages,
				{ protectedTags: 2, heuristics: {} },
				omp,
			);
			const before = await f.pass(0);
			const after = await f.pass(percent);
			expect(f.permitted()).toBe(true);
			const tags = f.toolTags();
			const dropped = tags.filter((tag) => tag.status === "dropped");
			const active = tags.filter((tag) => tag.status === "active");
			expect(dropped.length).toBeGreaterThan(0);
			expect(active.length).toBeGreaterThan(0);
			return { f, before, after, dropped, active };
		};

		// At 90% the newest calls with small inputs are kept with their real
		// arguments; at 96% every selected call is removed. A selected call that
		// is removed has its removal recorded as before; one that is kept records
		// none and keeps the native input the host gave it.
		for (const percent of [90, 96])
			for (const custom of [false, true])
				it(`a ${custom ? "custom" : "function"} call the emergency drop selects at ${percent}% has its removal recorded only when it is removed`, async () => {
					const { f, before, after, dropped } = await selectionScenario(
						custom,
						"selected",
						percent,
					);
					const saved = f.savedInputs();
					for (const tag of dropped) {
						expect(tag.dropMode).toBe(percent < 95 ? "skeleton_real" : "full");
						expect(hasCall(after, tag.messageId)).toBe(percent < 95);
						if (percent >= 95) {
							expect(saved.get(tag.messageId)).toBe(NATIVE_TOOL_REMOVAL_MARKER);
							expect(nativeItem(after, tag.messageId)).toBeUndefined();
						} else {
							expect(saved.has(tag.messageId)).toBe(false);
							expect(nativeItem(after, tag.messageId)).toEqual(
								nativeItem(before, tag.messageId),
							);
						}
					}
				});

		for (const percent of [90, 96])
			for (const custom of [false, true])
				it(`the ${custom ? "custom" : "function"} calls an emergency drop at ${percent}% measures but keeps carry their own native input`, async () => {
					const { f, before, after, active } = await selectionScenario(
						custom,
						"measured",
						percent,
					);
					const saved = f.savedInputs();
					for (const tag of active) {
						expect(saved.has(tag.messageId)).toBe(false);
						expect(nativeItem(after, tag.messageId)).toEqual(
							nativeItem(before, tag.messageId),
						);
					}
				});
	});
}

describe("asking whether a call could be removed", () => {
	it("answers as the authorization would, without recording a removal", () => {
		const db = createTestDb();
		try {
			const sessionId = "probe-without-recording";
			const saved = new Map<string, string>();
			const ask = (callId: string, canApply: boolean) =>
				probePiToolRemoval({ db, sessionId, callId, saved, canApply });
			// A pass that may not record a removal cannot remove a call whose
			// removal is not recorded yet.
			expect(ask("call-a", false)).toBe(false);
			expect(ask("call-a", true)).toBe(true);
			expect(getNativeToolInputs(db, sessionId).size).toBe(0);
			expect(saved.size).toBe(0);
			// A recorded removal stays removable on every pass.
			saved.set("call-b", NATIVE_TOOL_REMOVAL_MARKER);
			expect(ask("call-b", false)).toBe(true);
			// So does one the current removal batch has planned but not yet written.
			db.transaction(() =>
				withPiToolRemovalBatch({ db, sessionId, saved }, (flush) => {
					expect(
						authorizePiToolRemoval({
							db,
							sessionId,
							callId: "call-c",
							saved,
							canApply: true,
						}),
					).toBe(true);
					expect(ask("call-c", false)).toBe(true);
					flush();
				}),
			).immediate();
			// A session whose native state could not be read keeps every call.
			expect(
				probePiToolRemoval({
					db,
					sessionId,
					callId: "call-b",
					saved: undefined,
					canApply: true,
				}),
			).toBe(false);
		} finally {
			db.close();
		}
	});
});
