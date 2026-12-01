import { expect, spyOn, test } from "bun:test";
import { sessionDecisionCalibration } from "@magic-context/core/features/magic-context/session-decision-calibration";
import { updateSessionMeta } from "@magic-context/core/features/magic-context/storage-meta";
import { closeQuietly } from "@magic-context/core/shared/sqlite-helpers";
import {
	clearContextHandlerSession,
	__test as contextInternals,
	registerPiContextHandler,
} from "./context-handler";
import { readPiLkgFitEnvelope } from "./pi-lkg-fit-envelope";
import * as pressure from "./pi-pressure";
import { estimatePiOutgoingInputTokens } from "./pi-raw-fallback";
import { loadPiToolWireSchema } from "./pi-tool-wire-schema";
import {
	createFakePi,
	createTestDb,
	fakeContext,
	userMessage,
} from "./test-utils.test";
import { tokenizePiMessages } from "./tokenize-pi-messages";

test("Pi prices suspect-reading pressure like the outgoing request and replays a defer", async () => {
	const db = createTestDb();
	const id = "calibrated-pressure-fallback";
	const model = {
		provider: "gateway",
		id: "claude-opus-5",
		contextWindow: 100_000,
	};
	const key = "gateway/claude-opus-5";
	const fake = createFakePi();
	const pi = {
		...fake.pi,
		getAllTools: () => [
			{ name: "read", description: "word ".repeat(3_000), parameters: {} },
		],
	};
	const system = "word ".repeat(8_000);
	const getMessages = () => [userMessage("word ".repeat(20_001), 1)];
	const resolve = spyOn(pressure, "resolvePiPressureSnapshotWithEstimateGuard");
	const permissions: boolean[] = [];
	const restore = contextInternals.setPipelineResultObserverForTests(
		(session, result) => {
			if (session === id) permissions.push(result.prefixBustPermitted);
		},
	);
	try {
		updateSessionMeta(db, id, { isSubagent: true, piStableIdScheme: 1 });
		const calibration = sessionDecisionCalibration(db, id, {
			bustPermitted: true,
			modelKey: key,
		});
		const envelope = readPiLkgFitEnvelope(
			{ getSystemPrompt: () => system, model },
			pi,
			key,
			calibration,
			await loadPiToolWireSchema(),
		);
		if (!envelope)
			throw new Error("fixture must supply a measurable system/tool envelope");
		const messages = getMessages();
		const local = tokenizePiMessages(messages);
		const raw =
			local.conversation +
			local.toolCall +
			envelope.systemTokens +
			envelope.toolDefinitionTokens;
		// The combined count exceeds 40k only after the tokenizer's prose, system
		// and tool-definition counts are priced for Claude.
		expect(Math.abs(raw - 31_032)).toBeLessThan(40);

		registerPiContextHandler(pi as never, { db });
		const pass = async (tokens: number) => {
			const request = getMessages();
			const ctx = fakeContext(id, process.cwd(), ["u1"], request);
			const result = await fake.handlers.get("context")!(
				{ messages: request } as never,
				{
					...ctx,
					model,
					getSystemPrompt: () => system,
					getContextUsage: () => ({
						tokens,
						percent: tokens / 1_000,
						contextWindow: model.contextWindow,
					}),
				} as never,
			);
			return JSON.stringify(result);
		};
		const before = await pass(500);
		const served = JSON.parse(before) as { messages: unknown[] };
		const expected = estimatePiOutgoingInputTokens(served.messages, envelope);
		expect(Math.abs(expected.tokens - 48_232)).toBeLessThan(40);
		expect(expected.trusted).toBe(true);
		permissions.length = 0;
		const after = await pass(4_000_000);
		expect(
			resolve.mock.calls.filter(([input]) => input.sessionId === id).at(-1)?.[0]
				.fallbackInputTokens,
		).toBe(expected.tokens);
		expect(permissions).toEqual([false]);
		expect(after).toBe(before);
	} finally {
		restore();
		resolve.mockRestore();
		clearContextHandlerSession(id);
		closeQuietly(db);
	}
});
