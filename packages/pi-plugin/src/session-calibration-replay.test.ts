import { expect, test } from "bun:test";
import { sessionDecisionCalibration } from "@magic-context/core/features/magic-context/session-decision-calibration";
import { updateSessionMeta } from "@magic-context/core/features/magic-context/storage-meta";
import {
	_resetHarnessForTesting,
	setHarness,
} from "@magic-context/core/shared/harness";
import { closeQuietly } from "@magic-context/core/shared/sqlite-helpers";
import {
	clearContextHandlerSession,
	__test as contextInternals,
	registerPiContextHandler,
} from "./context-handler";
import {
	assistantMessage,
	createFakePi,
	createTestDb,
	fakeContext,
	userMessage,
} from "./test-utils.test";

for (const harness of ["pi", "omp"] as const) {
	test(`${harness} replays a request with an old model-name calibration on defer`, async () => {
		const db = createTestDb();
		_resetHarnessForTesting();
		setHarness(harness);
		const id = `${harness}-legacy-model-ratio`;
		const permissions: boolean[] = [];
		const restore = contextInternals.setPipelineResultObserverForTests(
			(session, result) => {
				if (session === id) permissions.push(result.prefixBustPermitted);
			},
		);
		try {
			const model = {
				provider: "gateway",
				id: "claude-opus-5",
				contextWindow: 100_000,
			};
			updateSessionMeta(db, id, { piStableIdScheme: 1 });
			const fake = createFakePi();
			registerPiContextHandler(fake.pi as never, {
				db,
				injection: { injectionBudgetTokens: 2_000, injectDocs: false },
			});
			const pass = async () => {
				const messages = [
					userMessage("Start the task", 1),
					assistantMessage("Task started", 2),
					userMessage("Continue", 3),
				];
				const ctx = fakeContext(
					id,
					process.cwd(),
					["u1", "a1", "u2"],
					messages,
				);
				const result = (await fake.handlers.get("context")!(
					{ messages } as never,
					{ ...ctx, model } as never,
				)) as { messages: unknown[] };
				return JSON.stringify(result.messages);
			};
			await pass();
			const legacy = {
				revision: "old-table",
				providerId: model.provider,
				modelId: model.id,
				source: "model-id",
				proseRatio: 1.571778,
				toolsRatio: 1.551639,
				systemRatio: 1.511497,
			};
			db.prepare(`UPDATE session_meta SET deferred_execute_state = json_set(
				COALESCE(deferred_execute_state, '{}'), '$.magicContextTokenizerCalibration.active', json(?)
			) WHERE session_id = ?`).run(JSON.stringify(legacy), id);
			const warm = await pass();
			permissions.length = 0;
			expect(await pass()).toBe(warm);
			expect(permissions).toEqual([false]);
			expect(sessionDecisionCalibration(db, id).toolsRatio).toBe(1);
		} finally {
			restore();
			clearContextHandlerSession(id);
			closeQuietly(db);
			_resetHarnessForTesting();
		}
	});

	test(`${harness} switches ratios without rewriting a deferred subagent request`, async () => {
		const db = createTestDb();
		_resetHarnessForTesting();
		setHarness(harness);
		const id = `${harness}-deferred-switch`;
		const permissions: boolean[] = [];
		const restore = contextInternals.setPipelineResultObserverForTests(
			(session, result) => {
				if (session === id) permissions.push(result.prefixBustPermitted);
			},
		);
		try {
			updateSessionMeta(db, id, { piStableIdScheme: 1, isSubagent: true });
			const fake = createFakePi();
			registerPiContextHandler(fake.pi as never, { db });
			const pass = async (idOfModel: string) => {
				const messages = [userMessage("Start the task", 1)];
				const ctx = fakeContext(id, process.cwd(), ["u1"], messages);
				const result = (await fake.handlers.get("context")!(
					{ messages } as never,
					{
						...ctx,
						model: {
							provider: "gateway",
							id: idOfModel,
							contextWindow: 100_000,
						},
					} as never,
				)) as { messages: unknown[] };
				return JSON.stringify(result.messages);
			};
			await pass("gpt-5");
			sessionDecisionCalibration(db, id, {
				bustPermitted: true,
				modelKey: "gateway/gpt-5",
			});
			const before = await pass("gpt-5");
			permissions.length = 0;
			expect(await pass("claude-opus-5")).toBe(before);
			expect(permissions).toEqual([false]);
			expect(sessionDecisionCalibration(db, id).toolsRatio).toBe(1.551639);
		} finally {
			restore();
			clearContextHandlerSession(id);
			closeQuietly(db);
			_resetHarnessForTesting();
		}
	});
}
