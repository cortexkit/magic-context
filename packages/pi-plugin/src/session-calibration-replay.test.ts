import { expect, spyOn, test } from "bun:test";
import * as calibrationModule from "@magic-context/core/features/magic-context/session-decision-calibration";
import { sessionDecisionCalibration } from "@magic-context/core/features/magic-context/session-decision-calibration";
import { getOrCreateSessionMeta } from "@magic-context/core/features/magic-context/storage";
import { updateSessionMeta } from "@magic-context/core/features/magic-context/storage-meta";
import {
	_resetHarnessForTesting,
	setHarness,
} from "@magic-context/core/shared/harness";
import * as logger from "@magic-context/core/shared/logger";
import { closeQuietly } from "@magic-context/core/shared/sqlite-helpers";
import {
	clearContextHandlerSession,
	__test as contextInternals,
	registerPiContextHandler,
} from "./context-handler";
import { __setPiHarnessKindForTesting } from "./pi-harness-kind";
import {
	assistantMessage,
	createFakePi,
	createTestDb,
	fakeContext,
	type PiMessage,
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

// Oh My Pi's side-turn marker: a developer reminder and a final user prompt,
// both attributed to the agent (prompts/system/side-channel-no-tools.md).
const OMP_SIDE_REMINDER =
	"<system-reminder>\nEphemeral side-channel turn; reuses current conversation context.\nTool catalog attached only to keep prompt cache warm; tools NOT available this turn.\nDo NOT emit tool calls; reply plain text only. Tool calls discarded without execution.\n</system-reminder>";

test("an OMP side turn sizes with its own model and leaves the session's calibration alone", async () => {
	const db = createTestDb();
	_resetHarnessForTesting();
	setHarness("omp");
	__setPiHarnessKindForTesting("omp");
	const id = "omp-side-turn-calibration";
	const calibrate = spyOn(calibrationModule, "sessionDecisionCalibration");
	const logs = spyOn(logger, "sessionLog");
	try {
		updateSessionMeta(db, id, { piStableIdScheme: 1 });
		const fake = createFakePi();
		registerPiContextHandler(fake.pi as never, { db });
		const main = [
			userMessage("Start the task", 1),
			assistantMessage("Task started", 2),
			userMessage("Continue", 3),
		];
		const pass = async (modelId: string, side = false) => {
			const messages = structuredClone(main);
			const event = side
				? [
						...messages,
						{
							role: "developer",
							attribution: "agent",
							content: OMP_SIDE_REMINDER,
							timestamp: 4,
						} as unknown as PiMessage,
						{
							...userMessage("a quick side question", 5),
							attribution: "agent",
						} as PiMessage,
					]
				: messages;
			const ctx = fakeContext(id, process.cwd(), ["u1", "a1", "u2"], messages);
			const result = (await fake.handlers.get("context")!(
				{ messages: event } as never,
				{
					...ctx,
					model: { provider: "gateway", id: modelId, contextWindow: 100_000 },
				} as never,
			)) as { messages: unknown[] };
			return JSON.stringify(result.messages);
		};
		await pass("gpt-5");
		sessionDecisionCalibration(db, id, {
			bustPermitted: true,
			modelKey: "gateway/gpt-5",
		});
		// Count every change of the stored calibration from here on, whichever
		// code path writes it.
		db.exec(`CREATE TABLE calibration_writes (n INTEGER);
			CREATE TRIGGER count_calibration_writes AFTER UPDATE OF deferred_execute_state ON session_meta
			WHEN (CASE WHEN json_valid(OLD.deferred_execute_state) THEN json_extract(OLD.deferred_execute_state, '$.magicContextTokenizerCalibration') END)
				IS NOT (CASE WHEN json_valid(NEW.deferred_execute_state) THEN json_extract(NEW.deferred_execute_state, '$.magicContextTokenizerCalibration') END)
			BEGIN INSERT INTO calibration_writes VALUES (1); END;`);
		const writes = () =>
			(
				db.prepare("SELECT COUNT(*) AS n FROM calibration_writes").get() as {
					n: number;
				}
			).n;
		const adoptionLogs = () =>
			logs.mock.calls.filter((call) =>
				call.map(String).join(" ").includes("calibration revision"),
			).length;
		const storedKeys = () => {
			const meta = getOrCreateSessionMeta(db, id);
			return [meta.lastObservedModelKey, meta.cachedM0ModelKey];
		};
		const before = await pass("gpt-5");
		const keysBefore = storedKeys();
		logs.mockClear();

		for (const side of [
			{ model: "claude-opus-5", toolsRatio: 1.551639 },
			// The same model as the session: nothing differs from its own reads.
			{ model: "gpt-5", toolsRatio: 0.84 },
		]) {
			calibrate.mockClear();
			await pass(side.model, true);
			const ratios = calibrate.mock.results.map(
				(result) => (result.value as { toolsRatio: number }).toolsRatio,
			);
			expect(ratios.length).toBeGreaterThan(0);
			expect([...new Set(ratios)]).toEqual([side.toolsRatio]);
			expect(writes()).toBe(0);
			expect(adoptionLogs()).toBe(0);
			expect(sessionDecisionCalibration(db, id)).toMatchObject({
				modelKey: "gateway/gpt-5",
				toolsRatio: 0.84,
			});
			expect(storedKeys()).toEqual(keysBefore);
		}

		expect(await pass("gpt-5")).toBe(before);
		expect(writes()).toBe(0);
		expect(adoptionLogs()).toBe(0);
	} finally {
		calibrate.mockRestore();
		logs.mockRestore();
		clearContextHandlerSession(id);
		closeQuietly(db);
		__setPiHarnessKindForTesting(undefined);
		_resetHarnessForTesting();
	}
});
