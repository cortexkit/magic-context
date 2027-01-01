import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import {
	getOrCreateSessionMeta,
	updateSessionMeta,
} from "@magic-context/core/features/magic-context/storage";
import type { Database } from "@magic-context/core/shared/sqlite";
import { closeQuietly } from "@magic-context/core/shared/sqlite-helpers";
import { persistPiPressureFromMessageEnd } from "./index";
import { extractAssistantUsage, piUsageInputTokens } from "./pi-pressure";
import {
	readPiProvenFloorRecord,
	recordPiProvenFloorModel,
} from "./pi-proven-floor";
import { assistantMessage, createTestDb } from "./test-utils.test";

// A provider extension runs a whole tool loop for one reply, adds its requests
// up, and states the conversation's size beside. Values from a user's database.
const MODEL = {
	api: "antigravity-acp",
	provider: "antigravity-acp-provider",
	id: "gemini-4-neon",
};
const KEY = `${MODEL.provider}/${MODEL.id}`;
const TURN = {
	input: 0,
	cacheRead: 2_836_798,
	cacheWrite: 0,
	output: 4_000,
	totalTokens: 2_840_798,
	contextTokens: 209_449,
	contextTokensSource: "server",
};
const SESSION = "ses-turn-totals";

function reply(usage: object, model = MODEL) {
	return assistantMessage("done", 10, {
		api: model.api,
		provider: model.provider,
		model: model.id,
		stopReason: "stop",
		usage,
	});
}
const reading = (usage: object, api = MODEL.api) =>
	piUsageInputTokens(extractAssistantUsage(reply(usage, { ...MODEL, api })));

describe("a turn's added-up requests beside the conversation's size", () => {
	test("the size that the server counted bounds the reading", () => {
		expect(reading(TURN)).toBe(209_449);
		// An extension with an API of its own.
		expect(reading(TURN, "some-api")).toBe(209_449);
		// Oh My Pi's built-in Antigravity provider names no source.
		expect(reading({ ...TURN, contextTokensSource: undefined })).toBe(209_449);
		// The reply is part of the conversation, so the size never raises it.
		expect(reading({ ...TURN, cacheRead: 200_000, totalTokens: 204_000 })).toBe(
			200_000,
		);
	});

	test("a size from elsewhere bounds nothing", () => {
		const one = { input: 180_000, output: 500, contextTokens: 90_000 };
		// Oh My Pi's Kiro provider works it out from the configured window.
		expect(reading(one, "kiro")).toBe(180_000);
		expect(reading({ ...one, contextTokensSource: "estimate" })).toBe(180_000);
		for (const contextTokens of [0, -1, 0.5, Number.NaN, "90000", undefined])
			expect(
				reading({ ...one, contextTokens, contextTokensSource: "server" }),
			).toBe(180_000);
	});
});

describe("the limit a session has proven", () => {
	let db: Database;
	beforeEach(() => {
		db = createTestDb();
	});
	afterEach(() => closeQuietly(db));

	const end = (usage: object, model = MODEL) =>
		persistPiPressureFromMessageEnd({
			db,
			sessionId: SESSION,
			message: reply(usage, model),
			piContextWindow: 1_048_576,
			piContextWindowSource: "catalog",
			piModel: { ...model, contextWindow: 1_048_576 },
		});
	const proven = (tokens: number, key = KEY) => {
		updateSessionMeta(db, SESSION, {
			observedSafeInputTokens: tokens,
			lastUsageContextLimit: tokens,
		});
		recordPiProvenFloorModel(db, SESSION, key, tokens);
	};

	test("a stored sum goes with the provider's next reply", async () => {
		proven(2_836_798);
		await end(TURN);
		const meta = getOrCreateSessionMeta(db, SESSION);
		expect(meta.lastInputTokens).toBe(209_449);
		expect(meta.observedSafeInputTokens).toBe(209_449);
		expect(meta.lastUsageContextLimit).toBeLessThanOrEqual(1_048_576);
		// From now on it's an ordinary floor: it rises and doesn't fall.
		await end({ contextTokens: 215_000, contextTokensSource: "server" });
		await end({ ...TURN, contextTokens: 40_000 });
		expect(readPiProvenFloorRecord(db, SESSION)).toEqual({
			modelKey: KEY,
			tokens: 215_000,
			withoutSums: true,
		});
	});

	test("a sum without the server's number doesn't stay either", async () => {
		await end(TURN);
		await end({ ...TURN, contextTokensSource: "estimate" });
		expect(getOrCreateSessionMeta(db, SESSION).observedSafeInputTokens).toBe(
			2_836_798,
		);
		await end({ ...TURN, contextTokens: 211_000 });
		expect(getOrCreateSessionMeta(db, SESSION).observedSafeInputTokens).toBe(
			211_000,
		);
	});

	test("another provider's floor stays as it was", async () => {
		const other = { api: "kiro", provider: "kiro", id: "claude" };
		proven(1_786_000, "kiro/claude");
		await end({ input: 5_000, output: 10, contextTokens: 6_000 }, other);
		expect(getOrCreateSessionMeta(db, SESSION).observedSafeInputTokens).toBe(
			1_786_000,
		);
		expect(readPiProvenFloorRecord(db, SESSION)).toEqual({
			modelKey: "kiro/claude",
			tokens: 1_786_000,
		});
	});
});
