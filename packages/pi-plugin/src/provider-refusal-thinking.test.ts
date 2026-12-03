import { expect, test } from "bun:test";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { runMigrations } from "../../plugin/src/features/magic-context/migrations";
import { getTagsBySession } from "../../plugin/src/features/magic-context/storage";
import { openDatabase } from "../../plugin/src/features/magic-context/storage-db";
import {
	getOrCreateSessionMeta,
	updateSessionMeta,
} from "../../plugin/src/features/magic-context/storage-meta";
import {
	getMergedReasoningStrippedIds,
	recordOverflowDetected,
} from "../../plugin/src/features/magic-context/storage-meta-persisted";
import { createTagger } from "../../plugin/src/features/magic-context/tagger";
import { isProviderSizeRefusal } from "../../plugin/src/hooks/magic-context/provider-refusal-count";
import { preloadTokenizer } from "../../plugin/src/hooks/magic-context/read-session-formatting";
import {
	_resetHarnessForTesting,
	setHarness,
} from "../../plugin/src/shared/harness";
import { createTestTempDirFromPath } from "../../plugin/src/shared/test-temp-dir";
import { registerPiContextHandler } from "./context-handler";
import {
	assistantMessage,
	createFakePi,
	fakeContext,
	heavyReasoningUsage,
	type PiMessage,
	toolResultMessage,
	userMessage,
} from "./test-utils.test";

test.each([
	"pi",
	"omp",
] as const)("%s: a tokenless size refusal drops tool output and invalidated signed thinking together", async (harness) => {
	await preloadTokenizer();
	setHarness(harness);
	const dir = createTestTempDirFromPath(join(tmpdir(), "refusal-thinking-pi-"));
	const db = openDatabase(join(dir, "context.db"))!;
	try {
		runMigrations(db);
		const sessionId = "signed-turn";
		const model = {
			provider: "anthropic",
			id: "claude-fable-5-2",
			api: "anthropic-messages",
			contextWindow: 60_000,
		};
		const modelKey = `${model.provider}/${model.id}`;
		getOrCreateSessionMeta(db, sessionId);
		updateSessionMeta(db, sessionId, { piStableIdScheme: 1 });
		const { pi, handlers } = createFakePi();
		const toolNames = ["bash", "read", "ctx_reduce"];
		Object.assign(pi, {
			getAllTools: () =>
				toolNames.map((name) => ({
					name,
					description: name,
					parameters: { type: "object", properties: {} },
				})),
			getActiveTools: () => toolNames,
			getSystemPrompt: () => "System instructions for Pi.",
		});
		const counts = registerPiContextHandler(pi as never, {
			db,
			tagger: createTagger(),
			heuristics: {},
		});
		const call = (id: string, name: string) => ({
			type: "toolCall" as const,
			id,
			name,
			arguments: { path: id },
		});
		const result = (
			id: string,
			name: string,
			output: string,
			timestamp: number,
		) =>
			({
				...toolResultMessage(id, output, timestamp),
				toolName: name,
			}) as PiMessage;
		const messages = (): PiMessage[] => [
			userMessage("Investigate", 1),
			...Array.from({ length: 5 }, (_, i) => [
				assistantMessage("", i * 10 + 2, {
					provider: model.provider,
					model: model.id,
					api: model.api,
					content: [call(`step-${i}`, "bash")],
				}),
				result(`step-${i}`, "bash", `${i}${" the".repeat(8_500)}`, i * 10 + 3),
			]).flat(),
			assistantMessage("", 90, {
				provider: model.provider,
				model: model.id,
				api: model.api,
				usage: heavyReasoningUsage(2_200),
				stopReason: "toolUse",
				content: [
					{
						type: "thinking",
						thinking: " the".repeat(2_200),
						thinkingSignature: "signed",
					},
					call("read", "read"),
				],
			}),
			result("read", "read", "tiny", 91),
		];
		const pass = async () => {
			const input = messages();
			const ids = input.map((_, i) => `entry-${i}`);
			const ctx = fakeContext(sessionId, dir, ids, input);
			const branch = ctx.sessionManager
				.getBranch()
				.map((entry, i) => ({ ...entry, parentId: i ? ids[i - 1]! : null }));
			const output = await handlers.get("context")!(
				{ messages: input } as never,
				{
					...ctx,
					sessionManager: {
						...ctx.sessionManager,
						getBranch: () => branch,
						getEntry: (id: string) => branch.find((entry) => entry.id === id),
						getLeafId: () => branch.at(-1)?.id,
					},
					model,
					getSystemPrompt: () => "System instructions for Pi.",
					getContextUsage: () => ({
						tokens: 10_000,
						percent: 16.7,
						contextWindow: 60_000,
					}),
				} as never,
			);
			return JSON.stringify(output);
		};
		expect(await pass()).toContain('"thinkingSignature":"signed"');
		const refusal = "prompt is too long";
		expect(isProviderSizeRefusal(refusal)).toBe(true);
		counts.refusal(sessionId, modelKey, counts.latest(sessionId), 46_000);
		expect(await pass()).not.toContain('"thinkingSignature":"signed"');
		expect(
			[...getMergedReasoningStrippedIds(db, sessionId)].some((id) =>
				id.startsWith("binding_mismatch:entry-"),
			),
		).toBe(true);
		expect(
			getTagsBySession(db, sessionId).filter(
				(tag) => tag.toolName === "bash" && tag.status === "dropped",
			).length,
		).toBeGreaterThan(0);
	} finally {
		db.close();
		_resetHarnessForTesting();
	}
});

test.each([
	"pi",
	"omp",
] as const)("%s: 16000 tokens of offered tools leave room to recover after a 50000-token refusal", async (harness) => {
	await preloadTokenizer();
	setHarness(harness);
	const dir = createTestTempDirFromPath(join(tmpdir(), "refusal-wide-tools-"));
	const db = openDatabase(join(dir, "context.db"))!;
	try {
		runMigrations(db);
		const sessionId = "wide-tools";
		const model = {
			provider: "anthropic",
			id: "claude-sonnet-4-6",
			api: "anthropic-messages",
			contextWindow: 150_000,
			maxTokens: 4_000,
		};
		const modelKey = `${model.provider}/${model.id}`;
		getOrCreateSessionMeta(db, sessionId);
		updateSessionMeta(db, sessionId, { piStableIdScheme: 1 });
		const { pi, handlers } = createFakePi();
		const toolNames = ["bash", "ctx_reduce"];
		const system = () => " the".repeat(1_500);
		Object.assign(pi, {
			getAllTools: () =>
				toolNames.map((name) => ({
					name,
					description: name === "bash" ? " the".repeat(16_000) : "Reduce",
					parameters: { type: "object", properties: {} },
				})),
			getActiveTools: () => toolNames,
			getSystemPrompt: system,
		});
		const counts = registerPiContextHandler(pi as never, {
			db,
			tagger: createTagger(),
			heuristics: {},
		});
		const pass = async (window: number) => {
			const messages: PiMessage[] = [
				userMessage("Start", 1),
				...Array.from({ length: 5 }, (_, i) => [
					assistantMessage("", i * 10 + 2, {
						provider: model.provider,
						model: model.id,
						api: model.api,
						content: [
							{
								type: "toolCall",
								id: `step-${i}`,
								name: "bash",
								arguments: { command: `step ${i}` },
							},
						],
					}),
					{
						...toolResultMessage(
							`step-${i}`,
							`${i}${" the".repeat(8_000)}`,
							i * 10 + 3,
						),
						toolName: "bash",
					} as PiMessage,
				]).flat(),
				userMessage("Continue", 100),
			];
			const ids = messages.map((_, i) => `entry-${i}`);
			const ctx = fakeContext(sessionId, dir, ids, messages);
			const branch = ctx.sessionManager
				.getBranch()
				.map((entry, i) => ({ ...entry, parentId: i ? ids[i - 1]! : null }));
			return handlers.get("context")?.(
				{ messages } as never,
				{
					...ctx,
					sessionManager: {
						...ctx.sessionManager,
						getBranch: () => branch,
						getEntry: (id: string) => branch.find((entry) => entry.id === id),
						getLeafId: () => branch.at(-1)?.id,
					},
					model,
					getSystemPrompt: system,
					getContextUsage: () => ({
						tokens: 100,
						percent: 0.2,
						contextWindow: window,
					}),
				} as never,
			);
		};
		await pass(150_000);
		const latest = counts.latest(sessionId);
		expect(latest).toBeDefined();
		recordOverflowDetected(
			db,
			sessionId,
			50_000,
			modelKey,
			"provider_overflow",
		);
		counts.refusal(sessionId, modelKey, latest);
		const recovered = await pass(50_000);
		expect(recovered).toBeDefined();
		expect(
			getTagsBySession(db, sessionId).filter(
				(tag) => tag.type === "tool" && tag.status === "dropped",
			).length,
		).toBeGreaterThan(0);
	} finally {
		db.close();
		_resetHarnessForTesting();
	}
});
