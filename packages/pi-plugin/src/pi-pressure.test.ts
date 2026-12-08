import { describe, expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import { resolveInputCapAdmission } from "@magic-context/core/shared/models-dev-cache";
import {
	capPiColdBudgets,
	clearPiCacheRead,
	computePiPressure,
	extractAssistantUsage,
	piInputCapUsageEntry,
	recordPiCacheRead,
} from "./pi-pressure";

interface SessionUsageFixture {
	assistant_message: {
		provider: string;
		model: string;
		usage: {
			input: number;
			output: number;
			cacheRead: number;
			cacheWrite: number;
			totalTokens: number;
		};
	};
	next_assistant_message: {
		usage: {
			input: number;
			output: number;
			cacheRead: number;
			cacheWrite: number;
			totalTokens: number;
		};
	};
}

const sessionFixture = JSON.parse(
	readFileSync(
		new URL("./__fixtures__/session-019de471-usage.json", import.meta.url),
		"utf8",
	),
) as SessionUsageFixture;

describe("Pi prompt usage accounting", () => {
	test("normalizes OpenAI input that already includes cached tokens", () => {
		const pressure = computePiPressure(
			{
				input: 255_834,
				output: 151,
				cacheRead: 247_514,
				cacheWrite: 0,
				totalTokens: 255_985,
			},
			204_000,
		);

		expect(pressure?.inputTokens).toBe(255_834);
		expect(pressure?.inputTokens).not.toBe(503_348);
	});

	test("rejects the captured impossible Codex reading as non-request usage", () => {
		const usage = extractAssistantUsage({
			role: "assistant",
			provider: sessionFixture.assistant_message.provider,
			model: sessionFixture.assistant_message.model,
			usage: sessionFixture.assistant_message.usage,
		});

		expect(computePiPressure(usage, 204_000, 272_000)).toBeNull();
	});

	test("accepts the next captured Codex reading and excludes output", () => {
		const usage = sessionFixture.next_assistant_message.usage;
		const pressure = computePiPressure(usage, 204_000, 272_000);

		expect(pressure?.inputTokens).toBe(140_654);
		expect(pressure?.inputTokens).not.toBe(usage.totalTokens);
	});
});

describe("Pi input cap cache state", () => {
	test("treats a missing entry as cold", () => {
		clearPiCacheRead("ses-cold");
		expect(piInputCapUsageEntry("ses-cold")).toBeUndefined();
		expect(
			resolveInputCapAdmission(piInputCapUsageEntry("ses-cold"), 1_000, 10_000),
		).toEqual({ cachedInputTokens: 0, cacheIsCold: true });
	});

	test("keeps the cached count warm within the TTL", () => {
		recordPiCacheRead("ses-warm", 120_000, 1_000);
		expect(
			resolveInputCapAdmission(piInputCapUsageEntry("ses-warm"), 5_000, 10_000),
		).toEqual({ cachedInputTokens: 120_000, cacheIsCold: false });
	});

	test("treats an expired entry as cold", () => {
		recordPiCacheRead("ses-old", 120_000, 1_000);
		expect(
			resolveInputCapAdmission(piInputCapUsageEntry("ses-old"), 20_000, 10_000),
		).toEqual({ cachedInputTokens: 0, cacheIsCold: true });
	});

	test("clears the cached count when the prefix is rewritten", () => {
		recordPiCacheRead("ses-clear", 50_000, 1_000);
		clearPiCacheRead("ses-clear");
		expect(piInputCapUsageEntry("ses-clear")).toBeUndefined();
	});

	test("caps every pass budget at the cold input cap", () => {
		expect(
			capPiColdBudgets(30_000, {
				usableSoft: 200_000,
				reclaimUsableWindow: 180_000,
				historyBudgetTokens: 120_000,
			}),
		).toEqual({
			usableSoft: 30_000,
			reclaimUsableWindow: 30_000,
			historyBudgetTokens: 30_000,
		});
		expect(capPiColdBudgets(undefined, { usableSoft: 200_000 })).toEqual({
			usableSoft: 200_000,
		});
		expect(capPiColdBudgets(30_000, { usableSoft: 200_000 })).toEqual({
			usableSoft: 30_000,
			historyBudgetTokens: 30_000,
		});
	});
});
